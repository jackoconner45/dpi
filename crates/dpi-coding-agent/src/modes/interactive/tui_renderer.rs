// The interactive renderer's host: the CLI's session spine joined to dpi-tui's main screen.
//
// The original starts interactive mode from `cli.ts` -> `main.ts`, builds settings, a session manager
// and the cwd-bound services, then hands a live `AgentSession` to its renderer. This module is that
// spine at the size this port needs:
//
//   1. settings and the transcript store are the real ported managers, behind the session's seams;
//   2. a provider is built from the user's credentials and `models.json` (or `--model provider/id`),
//      and requests go through `dpi-ai`'s facade rather than a fabricated transport;
//   3. the session runs on one agent thread and publishes events over a channel; the TUI thread owns
//      `Rc<RefCell<..>>` state and drains them, because `dpi-tui` is single-threaded;
//   4. Enter submits, configurable editor actions clear, interrupt or exit, and `/quit` stops the renderer.
//
// Slash commands go through `modes/interactive/commands`: the editor's submit hands the line to the agent
// thread, which runs the command's handler and answers with lines, blocks or a selector for this thread to
// mount. `/settings`, `/scoped-models`, `/resume`, `/login`, `/logout`, `/model`, `/thinking`, `/tree`,
// `/share` and `/bug` are mounted here; `/share` and `/bug` run their ported flows on this thread, with
// the summary `/bug` asks the model for produced on the agent thread. Scripted extensions can notify and
// register, but their `ui.*` dialogs, renderers and shortcuts are not mounted.

use std::cell::{Cell, RefCell};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use dpi_agent::{AgentInitialState, AgentOptions, HostClock, StreamFn};
use dpi_ai::apply_auth::CallerOptions;
use dpi_ai::auth::{
    AuthEvent, AuthInteraction, AuthPrompt, AuthType, CredentialStore, EnvApiKeyAuth, ModelsError,
    ModelsErrorCode, ProcessAuthContext, ProviderAuth,
};
use dpi_ai::models_facade::{FacadeDeps, FacadeProvider, stream_simple};
use dpi_ai::provider_registry::{
    ApiImplementations, CreateProviderOptions, Provider, ProviderStreams,
};
use dpi_ai_core::context::Context;
use dpi_ai_core::{AnyModel, JsonValue, Model, ModelThinkingLevel, Usage};
use dpi_tui::EditorComponent;
use dpi_tui::autocomplete::{
    AutocompleteItem, CombinedAutocompleteProvider, CommandEntry, FdFileSearch, SlashCommand,
};
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::Container;
use dpi_tui::components::editor::{Editor, EditorOptions, EditorTheme};
use dpi_tui::terminal::{ProcessTerminal, Terminal};
use dpi_tui::tui::{StopOptions, TuiMode as RendererMode};
use dpi_tui::tui_main_screen::TuiMainScreen;
use dpi_tui::{AltScreenOptions, TuiAltScreen};

use crate::cli::args::{Args, ArgsConfig, ArgsDiagnosticKind, parse_args, print_help};
use crate::core::agent_session::AgentSession;
use crate::core::agent_session::config::{
    CycleDirection, ModelMutationOptions, PromptOptions, PromptOptionsState, ResourceSnapshot,
    SessionDependencies, SystemPromptBuilder,
};
use crate::core::agent_session::events::AgentSessionEvent;
use crate::core::agent_session::seams::{
    BranchSummarizer, CompactionSettings, Compactor, ModelCatalog, ProjectedEntry,
    ResourceProvider, SessionEntry, SessionProjection, SessionStore, SettingsStore, Skill,
};
use crate::core::agent_session_runtime::{
    AgentSessionRuntime, CreateAgentSessionRuntimeResult, ForkPosition, RuntimeDependencies,
    RuntimeTarget, SessionFactory, SessionTeardown, StartReason,
};
use crate::core::agent_session_services::{
    AgentSessionServices, CreateServicesOptions, ExtensionRuntimeQueues, LoadExtensionsResult,
    ResourceLoader, create_agent_session_services,
};
use crate::core::auth_storage::AuthStorage;
use crate::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use crate::core::footer_data_provider::FooterDataProvider;
use crate::core::keybindings::{KeybindingsManager, NodePlatform, keybindings};
use crate::core::model_runtime::{ModelRuntime, ModelRuntimeOptions};
use crate::core::runtime_credentials::RuntimeCredentials;
use crate::core::sdk::{
    CreateAgentSessionOptions, ModelCatalogOf, NoTools, PendingEntry, SessionSettings,
    SessionTargets, resolve_session_options, thinking_level_of,
};
use crate::core::system_prompt::{
    BuildSystemPromptOptions, build_system_prompt, build_system_prompt_sections,
};
use crate::core::tools::index::{ToolsOptions, create_coding_tool_definitions_with_context};
use crate::messages::MessageContent;
use crate::modes::diagnostics_stderr::{ColorSupport, RuntimeDiagnostic, format_diagnostic};
use crate::modes::interactive::app_resources::AppResources;
use crate::modes::interactive::bug_report::{
    BugReportHost, BugReportRun, BugReportSession, BugReportUploader, ExtensionDescription,
    provider_description, resume_summary, run_bug_report,
};
use crate::modes::interactive::chat_viewport::{
    ChatViewport, FullscreenChatViewportOptions, create_chat_viewport,
};
use crate::modes::interactive::commands::{
    self as slash, Clipboard, CommandContext, CommandEnvironment, CommandSink, Dispatch, EasterEgg,
    Frame, HostAction, Selector,
};
use crate::modes::interactive::components::auth_menu::{self, LoginOption, LoginStep};
use crate::modes::interactive::components::custom_editor::{CustomEditor, CustomEditorOptions};
use crate::modes::interactive::components::extension_editor::{
    ExtensionEditorComponent, ExtensionEditorOptions,
};
use crate::modes::interactive::components::extension_input::{
    ExtensionInputComponent, ExtensionInputOptions,
};
use crate::modes::interactive::components::extension_selector::{
    ExtensionSelectorComponent, ExtensionSelectorOptions,
};
use crate::modes::interactive::components::footer::SessionFooter;
use crate::modes::interactive::components::login_dialog::LoginDialogComponent;
use crate::modes::interactive::components::mcp_manager::McpManagerComponent;
use crate::modes::interactive::components::model_selector::{
    ModelSelectorCallbacks, ModelSelectorComponent,
};
use crate::modes::interactive::components::oauth_selector::{
    AuthSelectorMode, AuthSelectorProvider, OAuthSelectorComponent,
};
use crate::modes::interactive::components::scoped_models_menu;
use crate::modes::interactive::components::scoped_models_selector::{
    EnabledIds, RefreshStatusKind, ScopedModelsSelectorComponent,
};
use crate::modes::interactive::components::session_menu;
use crate::modes::interactive::components::settings_menu::{
    self, LiveSettings, SettingsMenuHost, SettingsMenuSettings,
};
use crate::modes::interactive::components::settings_selector::{
    FullscreenExitOutput, QuietStartup, SessionShareDestination, SettingsSelectorComponent, TuiMode,
};
use crate::modes::interactive::components::status_indicator::WorkingStatusIndicator;
use crate::modes::interactive::components::thinking_selector::ThinkingSelectorComponent;
use crate::modes::interactive::components::tree_selector::TreeSelectorComponent;
use crate::modes::interactive::components::trust_selector::TrustSelectorComponent;
use crate::modes::interactive::extension_ui::{ExtensionUi, OneShot};
use crate::modes::interactive::header;
use crate::modes::interactive::session_share::{
    FlowUi, RadiusUploadResult, SessionShareContext, ShareToolSchema, SystemGh,
    export_session_html, share_session,
};
use crate::modes::interactive::session_start::{create_session_store, pick_session};
use crate::modes::interactive::theme::theme::{
    Theme, current_theme, get_terminal_theme, resolve_theme_setting, set_registered_themes,
    set_theme,
};
use crate::session_cwd::SessionCwdSource;
use crate::session_manager::SessionManager;
use crate::settings_manager::{
    DirectorySettingsLock, FileSettingsStorage, SettingsManager, SettingsScope,
};

/// A command the UI thread sends to the agent thread.
// The variants carry a whole event or a submitted line; the channel is one item at a time, so the
// enum's size is not a per-frame cost.
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Submit one line: a slash command, a bash command or a prompt.
    Submit {
        /// The line, trimmed.
        text: String,
        /// The terminal width, for `/debug`'s record.
        columns: usize,
        /// The terminal height, for `/debug`'s record.
        rows: usize,
        /// The screen as it was at submit, for `/debug`'s record.
        screen: Vec<String>,
    },
    /// Queue one prompt, which the UI thread already classified.
    ///
    /// `None` is a prompt with no delivery behaviour at all - a turn started when the agent is idle,
    /// which is what `dpi.sendUserMessage()` without `deliverAs` means.
    Prompt(
        String,
        Option<crate::core::agent_session::config::StreamingBehavior>,
    ),
    /// Cancel the running turn.
    Abort,
    /// Cancel the wait before a retry, the retry indicator's Escape (`session.abortRetry`).
    AbortRetry,
    /// Cancel a running compaction, the compaction spinner's Escape (`session.abortCompaction`).
    AbortCompaction,
    CycleThinking,
    SelectThinking(String, bool),
    NavigateTree(String, bool),
    CycleModel(CycleDirection),
    SelectModel(Model, bool),
    RefreshModels(Arc<ModelRuntime>, u64),
    Reload,
    /// `/new`.
    NewSession,
    /// `/clone`.
    CloneSession,
    /// `/fork` after the user chose a message.
    ForkEntry(String),
    /// `/import` after the user confirmed.
    ImportSession(String),
    /// `/resume`: open this stored session.
    SwitchSession(String),
    /// `/scoped-models`: replace the cycle list, which only the agent loop may mutate.
    SetScopedModels(EnabledIds),
    /// `/logout`: list the credentials the file holds, which is an async store read.
    ListCredentials,
    /// `/logout` after the user chose a provider.
    LogoutProvider(String),
    /// `/login` after the user chose a provider and a flow.
    LoginProvider {
        /// The provider to authenticate.
        provider_id: String,
        /// Its display name, for the dialog and the result.
        provider_name: String,
        /// The flow to run.
        auth_type: AuthType,
        /// The dialog's cancellation token, so a cancel stops the flow.
        cancel: dpi_ai_core::CancelToken,
    },
    /// `/bug` asked the session for its summary; only the agent thread can await it.
    BugSummary(Option<String>),
    /// `/mcp`'s manager chose an action: only the host's session thread can await it.
    McpAction {
        /// The server the action applies to.
        server: String,
        /// The action: `enable`, `disable`, `reconnect`, `signout`, `signin`, or `exposure:<value>`.
        action: String,
    },
    /// Leave the agent thread.
    Quit,
}

/// Which line kind a command wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineKind {
    Status,
    Warning,
    Error,
    /// An accent confirmation with its own padding, `ThemedText(..., 1, 1)` under a `Spacer(1)`.
    ///
    /// `/new` is the command that uses this shape in the original; a status line is dim and can be
    /// replaced in place, which is not what the confirmation is.
    Accent,
}

/// What the agent thread reports to the UI thread.
// A status or an event: the event variant is the agent's whole message, which is what a session
// subscription hands over. The channel is drained a few items per frame, so the size is not a cost.
#[allow(clippy::large_enum_variant)]
enum Update {
    /// A session event, which the viewport reduces into the transcript.
    Event(Box<AgentSessionEvent>),
    /// A prompt the session refused before any event was published.
    Refused(String),
    /// A status line: `showStatus`'s dim text.
    Line(LineKind, String),
    /// A status line in two tones: a confirmation and, under it, its muted detail. `/debug` is the
    /// only command that reports this way.
    InfoPair {
        /// The first line, in the accent colour.
        accent: String,
        /// The second line, in the muted colour.
        muted: String,
    },
    /// `showExtensionError`: an extension handler failed.
    ///
    /// The original draws two components - the message in the error colour and, dim and indented,
    /// the handler's own stack under it - which is why the stack is carried here rather than folded
    /// into `message`.
    ExtensionFailure {
        /// `Extension "<path>" error: <message>`, the row's text.
        message: String,
        /// The stack's lines, already trimmed, or none when the handler did not throw an `Error`.
        stack: Option<Vec<String>>,
    },
    /// A titled markdown block: `/session`, `/changelog`, `/hotkeys`, `/help`, `/debug`.
    Section {
        title: String,
        body: String,
        frame: Frame,
    },
    Status(String),
    /// A prompt that is about to be sent, for the editor's history.
    Prompted(String),
    /// A selector the user's command asked for.
    OpenSelector(Selector),
    /// The session was replaced by the runtime; the UI must re-attach to `session`.
    SessionReplaced(AgentSession),
    TreeNavigated(Vec<SessionEntry>, Option<String>),
    Reloaded(Vec<Theme>, Option<String>),
    ModelsRefreshed(crate::core::model_runtime::RefreshResult, u64),
    /// Text the UI thread must put in the editor, as after a fork.
    EditorText(String),
    /// An easter egg the transcript shows.
    EasterEgg(EasterEgg),
    /// `/share` asked for by a command; the flow runs on the UI thread.
    Share,
    /// `/bug` asked for by a command, with its optional description.
    Bug(Option<String>),
    /// Something the footer shows changed without a transcript entry.
    Refresh,
    /// The version check answered with a release newer than this build.
    VersionNotice(Box<crate::utils::version_check::LatestDpiRelease>),
    /// The package check answered with the installed packages that have updates.
    PackageNotices(Vec<String>),
    /// A `!`/`!!` command started; the UI mounts its running component under the editor.
    BashStarted {
        command: String,
        exclude_from_context: bool,
        /// Escape's handle on the child, so the interrupt key aborts it as the original does.
        cancel: crate::modes::interactive::bash_mode::BashCancellation,
    },
    /// One chunk of that command's output.
    BashChunk(String),
    /// `/logout`'s stored credentials, or why they could not be read.
    LogoutProviders(Result<Vec<dpi_ai::auth::CredentialInfo>, String>),
    /// An OAuth flow reported progress, which the mounted dialog shows.
    AuthEvent(AuthEvent),
    /// An OAuth flow asks the user something; the answer goes back through `reply`.
    AuthPrompt {
        /// What to ask.
        prompt: AuthPrompt,
        /// Where the answer goes. Dropping it cancels the prompt.
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    /// The login flow ended.
    AuthFinished {
        /// The provider.
        provider_id: String,
        /// Its display name.
        provider_name: String,
        /// The flow that ran.
        auth_type: AuthType,
        /// The failure, or what the flow did.
        result: Result<LoginOutcome, String>,
    },
    /// The command ended; the UI completes the component and moves it into the transcript.
    BashFinished {
        exit_code: Option<i32>,
        cancelled: bool,
        truncated: bool,
        full_output_path: Option<String>,
        full_output_error: Option<String>,
    },
    /// The bug report's summary came back from the model.
    BugSummary(Result<String, String>),
    /// An extension asked a `ctx.ui` question; the loop mounts the dialog and answers on `reply`.
    ExtensionDialog {
        /// `select`, `confirm`, `input`, `editor` or `custom`.
        kind: String,
        /// The request JSON the prelude built.
        request: String,
        /// Where the answer goes: `{"cancelled":true}` or `{"value": ...}`.
        reply: std::sync::mpsc::Sender<String>,
    },
}

/// The interactive renderer: the original's `TuiMainScreen | TuiAltScreen`.
///
/// The two renderers are separate types with separate frame models - the main screen repaints lines
/// in the scrollback, the alternate screen paints a fixed viewport from a layout root - so the host
/// keeps the mode as a tag and dispatches. Components hold `RenderHandle`s, so nothing in the
/// mounted tree knows which renderer it is in.
enum Renderer {
    /// The inline renderer; the transcript scrolls the terminal's own scrollback.
    Regular(Rc<RefCell<TuiMainScreen>>),
    /// The alternate-screen renderer, held for the whole session.
    Fullscreen(Rc<RefCell<TuiAltScreen>>),
}

impl Renderer {
    /// The renderer's mode, the original's `renderer.mode`.
    fn mode(&self) -> RendererMode {
        match self {
            Self::Regular(_) => RendererMode::Regular,
            Self::Fullscreen(_) => RendererMode::Fullscreen,
        }
    }

    fn columns(&self) -> usize {
        match self {
            Self::Regular(base) => base.borrow().columns(),
            Self::Fullscreen(base) => base.borrow().columns(),
        }
    }

    fn rows(&self) -> usize {
        match self {
            Self::Regular(base) => base.borrow().rows(),
            Self::Fullscreen(base) => base.borrow().rows(),
        }
    }

    fn add_child(&self, component: SharedComponent) {
        match self {
            Self::Regular(base) => base.borrow().add_child(component),
            Self::Fullscreen(base) => base.borrow().add_child(component),
        }
    }

    fn clear(&self) {
        match self {
            Self::Regular(base) => base.borrow().clear(),
            Self::Fullscreen(base) => base.borrow().clear(),
        }
    }

    fn set_focus(&self, component: Option<SharedComponent>) {
        match self {
            Self::Regular(base) => base.borrow().set_focus(component),
            Self::Fullscreen(base) => base.borrow().set_focus(component),
        }
    }

    fn request_render(&self, force: bool) {
        match self {
            Self::Regular(base) => base.borrow().request_render(force),
            Self::Fullscreen(base) => base.borrow().request_render(force),
        }
    }

    fn run_due_work(&self) {
        match self {
            Self::Regular(base) => base.borrow().run_due_work(),
            Self::Fullscreen(base) => base.borrow().run_due_work(),
        };
    }

    fn poll_terminal_input(&self, now_ms: u64) -> bool {
        match self {
            Self::Regular(base) => base.borrow().poll_terminal_input(now_ms),
            Self::Fullscreen(base) => base.borrow().poll_terminal_input(now_ms),
        }
    }

    /// The document as lines: `/debug` records it, and it is the whole frame in fullscreen.
    fn render(&self, width: usize) -> Vec<String> {
        match self {
            Self::Regular(base) => base.borrow().render(width),
            Self::Fullscreen(base) => base.borrow().alt_screen_render(width),
        }
    }

    fn is_stopped(&self) -> bool {
        match self {
            Self::Regular(base) => base.borrow().is_stopped(),
            Self::Fullscreen(base) => base.borrow().is_stopped(),
        }
    }

    fn start(&self) {
        match self {
            Self::Regular(base) => TuiMainScreen::start(base),
            Self::Fullscreen(base) => TuiAltScreen::start(base),
        }
    }

    fn stop(&self, options: StopOptions) {
        match self {
            Self::Regular(base) => base.borrow().stop(options),
            Self::Fullscreen(base) => base.borrow().stop(options),
        }
    }

    fn render_handle(&self) -> dpi_tui::render_handle::RenderHandle {
        match self {
            Self::Regular(base) => TuiMainScreen::render_handle(base),
            Self::Fullscreen(base) => TuiAltScreen::render_handle(base),
        }
    }

    /// Install the persistent layout root. Only a viewport renderer has one; the main screen draws
    /// the mounted children, so the call is the original's `isViewportTUI` guard.
    fn set_layout_root(&self, root: Option<SharedComponent>) {
        if let Self::Fullscreen(base) = self {
            base.borrow().set_layout_root(root);
        }
    }

    /// Copy a finished selection at once, or wait for the copy key.
    fn set_copy_on_select(&self, enabled: bool) {
        if let Self::Fullscreen(base) = self {
            base.borrow().set_copy_on_select(enabled);
        }
    }

    /// Change the wheel line count. Only the fullscreen renderer scrolls by wheel.
    fn set_wheel_scroll_lines(&self, lines: dpi_tui::wheel_scroll::WheelScrollLines) {
        if let Self::Fullscreen(base) = self {
            base.borrow().set_wheel_scroll_lines(lines);
        }
    }
}

/// The containers the fullscreen layout root renders: the original's five region containers,
/// created once and refilled on every redraw because the port rebuilds component trees rather than
/// mutating containers.
struct FullscreenLayout {
    /// Header, resources, managed-tool status and the transcript.
    document: Rc<RefCell<Container>>,
    /// Queued messages and the running `!` command.
    pending: Rc<RefCell<Container>>,
    /// The transient status line above the editor.
    status: Rc<RefCell<Container>>,
    /// The selector or the editor.
    editor: Rc<RefCell<Container>>,
    footer: Rc<RefCell<Container>>,
    /// The transcript scroll view, so the scrollbar setting can be re-applied.
    transcript: Rc<RefCell<dpi_tui::components::scroll_view::ScrollView>>,
}

impl FullscreenLayout {
    /// Builds the five containers, installs the persistent root on `renderer`, and keeps the pieces
    /// a later redraw or a settings change needs.
    fn install(renderer: &Renderer, settings: &dyn SettingsMenuSettings) -> Self {
        let container = || Rc::new(RefCell::new(Container::new()));
        let document = container();
        let pending = container();
        let status = container();
        let editor = container();
        let footer = container();
        let theme = current_theme();
        let track_theme = Arc::clone(&theme);
        let thumb_theme = Arc::clone(&theme);
        let viewport = create_chat_viewport(FullscreenChatViewportOptions {
            document: Rc::clone(&document) as SharedComponent,
            pending_messages: Rc::clone(&pending) as SharedComponent,
            status: Rc::clone(&status) as SharedComponent,
            editor: Rc::clone(&editor) as SharedComponent,
            footer: Rc::clone(&footer) as SharedComponent,
            // Extension widgets: the port has no widget containers, as in the regular renderer.
            widgets_above: None,
            widgets_below: None,
            scrollbar: settings_menu::fullscreen_scrollbar(settings),
            scrollbar_track_style: Some(Rc::new(move |text: &str| {
                track_theme.fg("scrollbarTrack", text)
            })),
            scrollbar_thumb_style: Some(Rc::new(move |text: &str| {
                thumb_theme.fg("scrollbarThumb", text)
            })),
        });
        renderer.set_layout_root(Some(viewport.root));
        Self {
            document,
            pending,
            status,
            editor,
            footer,
            transcript: viewport.transcript,
        }
    }

    /// Re-applies the settings the renderer holds in its own state, the original's
    /// `applyFullscreenScrollbarSetting` plus the two `setCopyOnSelect`/`setWheelScrollLines` calls.
    fn apply_settings(&self, renderer: &Renderer, settings: &dyn SettingsMenuSettings) {
        renderer.set_copy_on_select(settings_menu::fullscreen_copy_on_select(settings));
        renderer.set_wheel_scroll_lines(settings_menu::fullscreen_wheel_scroll_lines(settings));
        self.transcript
            .borrow_mut()
            .set_scrollbar(settings_menu::fullscreen_scrollbar(settings));
    }
}

/// Replaces a region container's children.
///
/// The original appends to these containers as messages arrive; the port rebuilds the trees on
/// every redraw, so the refill is the equivalent write and the root itself never changes.
fn fill_container(container: &Rc<RefCell<Container>>, children: Vec<SharedComponent>) {
    let mut container = container.borrow_mut();
    container.clear();
    for child in children {
        container.add_child(child);
    }
}

/// Which renderer to build: `--tui-mode` when the CLI gave one, else the `tuiMode` setting and its
/// default. The original computes the same value in `InteractiveMode`'s constructor.
fn renderer_mode(
    requested: Option<crate::cli::args::TuiMode>,
    store: &dyn SettingsMenuSettings,
) -> RendererMode {
    let mode = requested.map_or_else(
        || settings_menu::tui_mode(store),
        |mode| match mode {
            crate::cli::args::TuiMode::Regular => TuiMode::Regular,
            crate::cli::args::TuiMode::Fullscreen => TuiMode::Fullscreen,
        },
    );
    match mode {
        TuiMode::Regular => RendererMode::Regular,
        TuiMode::Fullscreen => RendererMode::Fullscreen,
    }
}

/// A renderer mode as the `/settings` row spells it.
fn settings_mode(mode: RendererMode) -> TuiMode {
    match mode {
        RendererMode::Regular => TuiMode::Regular,
        RendererMode::Fullscreen => TuiMode::Fullscreen,
    }
}

/// Whether leaving the renderer leaves the frame it painted in place.
///
/// `stopInteractiveTui` switches a fullscreen renderer to the regular one when the exit output is
/// `transcript`, which prints the document, and then stops a regular renderer - whose stop leaves
/// the output alone. With `resume-hint` it stops the alternate screen with `preserveScreen: true` and
/// prints only the resume command. The alternate screen's `preserve_screen` is the same two shapes.
fn exit_preserves_screen(mode: RendererMode, output: FullscreenExitOutput) -> bool {
    mode == RendererMode::Fullscreen && output == FullscreenExitOutput::ResumeHint
}

/// The fullscreen renderer's options, the original's `createInteractiveTui` fullscreen branch.
fn fullscreen_options(settings: &dyn SettingsMenuSettings) -> AltScreenOptions {
    let theme = current_theme();
    let match_theme = Arc::clone(&theme);
    let current_theme_arc = Arc::clone(&theme);
    AltScreenOptions {
        wheel_scroll_lines: Some(settings_menu::fullscreen_wheel_scroll_lines(settings)),
        copy_on_select: Some(settings_menu::fullscreen_copy_on_select(settings)),
        search_match_style: Some(Rc::new(move |text: &str| {
            match_theme.underline(
                &match_theme.bg("searchMatchBg", &match_theme.fg("searchMatchText", text)),
            )
        })),
        search_current_match_style: Some(Rc::new(move |text: &str| {
            let matched = current_theme_arc.bg(
                "searchMatchBg",
                &current_theme_arc.fg("searchMatchText", text),
            );
            current_theme_arc.bold(&current_theme_arc.inverse(&matched))
        })),
        search_navigation_button_style: Some(Rc::new(|text: &str, hovered: bool| {
            if hovered {
                format!("\x1b[4m{text}\x1b[24m")
            } else {
                text.to_owned()
            }
        })),
        scroll_to_end_indicator: Some(Rc::new(|| {
            let shortcut =
                crate::modes::interactive::components::keybinding_hints::key_display_text(
                    "tui.altScreen.bottom",
                );
            let label = if shortcut.is_empty() {
                " ↓ Jump to latest message ".to_owned()
            } else {
                format!(" ↓ Jump to latest message · {shortcut} ")
            };
            let theme = current_theme();
            theme.bg("selectedBg", &theme.fg("text", &label))
        })),
        open_url: Some(Rc::new(|url: &str| {
            crate::utils::open_browser::open_browser(url);
        })),
        // The original also forwards `onRightClickPaste` to the editor's clipboard paste; the port
        // has no synthetic paste path (its right-click handling lives in the editor's terminal
        // input), so the renderer leaves the handler unset. See REMAINING.md 5.3.
        ..AltScreenOptions::default()
    }
}

/// The UI thread's state. The TUI handle stays outside it so input dispatch can borrow `State`
/// mutably without a re-entrant borrow of the renderer.
struct State {
    tui: Rc<Renderer>,
    /// In fullscreen: the containers the layout root renders. `None` in regular mode, where the
    /// renderer draws the mounted children directly.
    layout: Option<FullscreenLayout>,
    editor: Rc<RefCell<CustomEditor>>,
    /// The editor slot as the layout mounts it: a custom `ctx.ui.setEditorComponent` component takes
    /// the keystrokes when one is installed, and the built-in editor otherwise. One instance for the
    /// whole session, because the TUI's focus is a component identity.
    editor_slot: SharedComponent,
    editor_theme: Rc<RefCell<Arc<Theme>>>,
    completion_session: AgentSession,
    completion_settings: Option<Arc<AppSettings>>,
    footer: Rc<RefCell<SessionFooter>>,
    viewport: ChatViewport,
    /// The dim status line above the editor, for transient notices the transcript does not keep.
    status: Option<String>,
    /// The mounted selector, menu or overlay: at most one, and it takes the editor's place.
    selector: Option<SharedComponent>,
    /// The model menu, kept separately so a catalog refresh can reach it.
    model_selector: Option<Rc<RefCell<ModelSelectorComponent>>>,
    /// The `/scoped-models` menu, kept separately for the same refresh.
    scoped_selector: Option<Rc<RefCell<ScopedModelsSelectorComponent>>>,
    /// The generation the scoped menu's refresh was started with, so a late answer cannot repaint a
    /// menu the user already closed and reopened.
    scoped_generation: u64,
    /// Blocks the commands added to the transcript: `/session`, `/changelog`, `/hotkeys`, `/help`.
    sections: Vec<SharedComponent>,
    /// The startup header's rows: a spacer, the logo and key hints, a spacer.
    header: Vec<SharedComponent>,
    /// The loaded-resource listing, kept out of the chat so clearing the transcript keeps it.
    resources: Vec<SharedComponent>,
    /// The startup changelog block, between the listing and the warnings.
    changelog: Vec<SharedComponent>,
    /// The update notices the startup checks append after the transcript.
    notices: Vec<SharedComponent>,
    /// `getStartupExpansionState`: whether the header and the listing show their expanded bodies.
    startup_expanded: Rc<Cell<bool>>,
    /// The `!` command currently running under the editor.
    bash: crate::modes::interactive::bash_mode::BashExecutionHost,
    /// The running command's line, kept for the transcript entry that replaces the component.
    bash_command: String,
    /// Whether the running command's output stays out of the model's context (`!!`).
    bash_excluded: bool,
    /// Escape's handle on the running child; `None` when no command is running.
    bash_cancel: Option<crate::modes::interactive::bash_mode::BashCancellation>,
    /// A selector a command asked for, which the next loop iteration mounts.
    pending_selector: Option<Selector>,
    /// Whether `/share` is waiting for the loop to run its flow.
    pending_share: bool,
    /// `/bug`'s description, waiting for the loop to run its flow.
    pending_bug: Option<Option<String>>,
    /// The `/bug` flow waiting on a dialog or on the session's summary.
    bug_run: Option<Rc<RefCell<BugReportRun>>>,
    /// The summary `/bug` asked the agent thread for; the loop resumes the flow with it.
    pending_bug_summary: Option<Result<String, String>>,
    /// The keybindings a `/bug` description editor uses.
    keybindings: Rc<RefCell<KeybindingsManager>>,
    /// The sender the flows use to ask the agent thread for their background step.
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
    selector_generation: u64,
    /// A repaint is due from a selector callback, which runs outside this loop's input dispatch.
    needs_redraw: bool,
    /// The user asked to leave from inside a selector (`app.exit` in the session picker).
    exit_requested: bool,
    /// The login step a callback asked for, which the next loop iteration mounts.
    pending_login: Option<(LoginStep, LoginContext)>,
    /// A selector callback asked to close the mounted selector.
    pending_close: bool,
    /// The answer the login flow is waiting for.
    pending_auth_reply: Option<tokio::sync::oneshot::Sender<Result<String, String>>>,
    /// The mounted dialog input whose value answers `pending_auth_reply`.
    pending_dialog_input: Option<tokio::sync::oneshot::Receiver<Result<String, String>>>,
    /// The mounted login dialog's cancellation token.
    pending_login_cancel: Option<dpi_ai_core::CancelToken>,
    /// The mounted login dialog, which a prompt selector replaces and the answer restores.
    auth_dialog: Option<Rc<RefCell<LoginDialogComponent>>>,
    /// The chosen label of the mounted auth prompt, written by its callback.
    pending_prompt_choice: Rc<RefCell<Option<String>>>,
    /// The rows the mounted auth prompt offers, so a label maps back to an option id.
    pending_prompt_options: Vec<dpi_ai::auth::AuthSelectOption>,
    /// The menus the running login came from, so a cancel returns to them.
    login_context: Option<LoginContext>,
    /// `/logout`'s credential list, waiting for the loop to mount the picker.
    pending_logout: Option<Result<Vec<dpi_ai::auth::CredentialInfo>, String>>,
    /// Whether the login dialog was cancelled, which answers a pending prompt and stops the flow.
    login_cancelled: bool,
    /// The managed-tool status block's leading spacer has been added.
    managed_tool_status_started: bool,
    /// The startup status lines, drawn above the restored transcript as the original draws them before
    /// its initial messages.
    /// The managed-tool status lines a later report adds, kept out of the transcript so a clear keeps
    /// them.
    managed_tool_status: Vec<SharedComponent>,
    /// The leaf the footer was last computed for, so an append the session does not announce still
    /// refreshes the context figure.
    footer_leaf: Option<String>,
    /// The channel the agent thread reports on; a replacement re-subscribes through it.
    updates: std::sync::mpsc::Sender<Update>,
    /// The event subscription, replaced when the session is replaced.
    subscription: Option<crate::core::agent_session::Subscription>,
    /// What the loaded extensions set through `ctx.ui`, read each frame.
    extension_ui: crate::modes::interactive::extension_ui::ExtensionUi,
    /// The editor commands already carried out, so one is not applied twice.
    extension_applied: crate::modes::interactive::extension_ui::OneShot,
    /// The runtime the `ctx.ui` state is read from; `None` in a host without extensions.
    extensions: Option<Arc<ExtensionRuntimeBinding>>,
    /// The dialog an extension asked for, which the next loop iteration mounts.
    pending_extension_dialog: Option<ExtensionDialog>,
    /// The loader row a running turn shows in the editor's border.
    working_indicator: Option<
        Rc<RefCell<crate::modes::interactive::components::status_indicator::StatusIndicator>>,
    >,
    /// The animation the mounted loader was built with, so `setWorkingIndicator` rebuilds it.
    working_options:
        Option<crate::modes::interactive::components::status_indicator::WorkingIndicatorOptions>,
    /// The retry countdown, when a turn is waiting to try again.
    ///
    /// It owns the editor's indicator slot while it is mounted: the original's `showStatusIndicator`
    /// replaces the working loader with a `RetryStatusIndicator`, and clears it when the retry runs.
    retry_indicator: Option<
        Rc<RefCell<crate::modes::interactive::components::status_indicator::RetryStatusIndicator>>,
    >,
    /// When the retry countdown last lost a second.
    retry_tick_ms: u64,
    /// The compaction spinner, while a compaction runs.
    compaction_indicator: Option<
        Rc<RefCell<crate::modes::interactive::components::status_indicator::StatusIndicator>>,
    >,
    /// The footer's data: the extension statuses are written here, as the original writes them.
    footer_data: Arc<FooterDataProvider>,
}

/// One `ctx.ui` question an extension asked, waiting for the user.
struct ExtensionDialog {
    /// `select`, `confirm`, `input`, `editor` or `custom`.
    kind: String,
    /// The request the prelude built.
    request: dpi_ai_core::JsonValue,
    /// Where the answer goes.
    reply: std::sync::mpsc::Sender<String>,
}

impl State {
    /// Mount the transcript and the editor, in that order.
    ///
    /// The two renderers mount differently: the main screen takes the region children directly,
    /// while the fullscreen layout root renders the five region containers, which this refills. The
    /// component lists are shared, so the two modes draw the same blocks in the same order.
    fn redraw(&self) {
        match &self.layout {
            Some(layout) => {
                fill_container(&layout.document, self.document_children());
                let mut pending = self.viewport.pending_children();
                if let Some(bash) = self.bash.component() {
                    pending.push(bash);
                }
                fill_container(&layout.pending, pending);
                fill_container(&layout.status, self.fullscreen_status_children());
                fill_container(&layout.editor, vec![self.editor_slot()]);
                let mut footer_children = self.below_children();
                footer_children.push(
                    crate::modes::interactive::components::extension_footer::extension_footer_component(
                        Rc::clone(&self.footer),
                        self.extensions.clone(),
                    ),
                );
                fill_container(&layout.footer, footer_children);
            }
            None => {
                self.tui.clear();
                for child in self.document_mount_children() {
                    self.tui.add_child(child);
                }
            }
        }
        self.tui.request_render(false);
    }

    /// The rows a regular renderer would print for this tree.
    ///
    /// `stopInteractiveTui` switches to the regular renderer before printing the transcript, and
    /// that renderer draws exactly the children it mounts - which is the list the regular branch of
    /// `redraw` builds. Rendering the same list here is the port's version of that switch: the
    /// terminal is owned by the fullscreen renderer, so a second renderer cannot be built.
    fn document_mount_children(&self) -> Vec<SharedComponent> {
        let mut children: Vec<SharedComponent> = Vec::new();
        children.extend(self.document_children());
        children.extend(self.viewport.pending_children());
        children.extend(self.status_children());
        // `widgetContainerAbove` holds a default spacer whenever the extensions put nothing there
        // (`renderWidgetContainer(.., spacerWhenEmpty = true)`); `status_children` already opens with
        // one when widgets exist.
        if !self.has_extension_widget(false) {
            children.push(spacer(1));
        }
        children.push(self.editor_slot());
        children.extend(self.below_children());
        // The footer slot: a custom `ctx.ui.setFooter` component when one is installed, the
        // built-in footer otherwise.
        children.push(
            crate::modes::interactive::components::extension_footer::extension_footer_component(
                Rc::clone(&self.footer),
                self.extensions.clone(),
            ),
        );
        children
    }

    /// The document region: the header, the listing, the startup status, the transcript and the
    /// command blocks, in the original's order inside `documentContainer`.
    fn document_children(&self) -> Vec<SharedComponent> {
        let mut children: Vec<SharedComponent> = Vec::new();
        // The header slot: a custom `ctx.ui.setHeader` component replaces the startup header's
        // children, exactly as the original swaps the child in its header container.
        children.push(
            crate::modes::interactive::components::extension_header::extension_header_component(
                self.header.clone(),
                self.extensions.clone(),
            ),
        );
        children.extend(self.resources.iter().map(Rc::clone));
        // The changelog block is a `chatContainer` child added right after the listing, so it sits
        // above the startup warnings the original also appends there.
        children.extend(self.changelog.iter().map(Rc::clone));
        // The startup notices are transcript entries now (`Entry::Notice`), so they draw with the rest
        // of the conversation and land under a replayed history exactly as the original's do.
        children.extend(self.viewport.children());
        children.extend(self.managed_tool_status.iter().map(Rc::clone));
        // The update notices are appended to the chat when their checks answer, which is after the
        // transcript and any startup warning the original had already drawn.
        children.extend(self.notices.iter().map(Rc::clone));
        children.extend(self.sections.iter().map(Rc::clone));
        children
    }

    /// The status line above the editor, from the transcript's `statusContainer` counterpart.
    ///
    /// The extension widgets with `placement: "aboveEditor"` follow it, with the blank line the
    /// original's leading spacer leaves before the editor.
    fn status_children(&self) -> Vec<SharedComponent> {
        let mut children: Vec<SharedComponent> =
            self.status.as_ref().map_or_else(Vec::new, |status| {
                vec![Rc::new(RefCell::new(dpi_tui::components::basic::Text::new(
                    status.clone(),
                    1,
                    0,
                    None,
                ))) as SharedComponent]
            });
        if self.has_extension_widget(false) {
            children.push(spacer(1));
        }
        children.extend(self.extension_widget_rows(false));
        children
    }

    /// The `status` slot in fullscreen, which is the original's `widgetContainerAbove`.
    ///
    /// The original mounts that container with `spacerWhenEmpty = true`, so an empty one still draws
    /// its one blank row between the transcript and the editor. The regular path gets the same row
    /// from `document_mount_children`; the fullscreen path has to add it here.
    fn fullscreen_status_children(&self) -> Vec<SharedComponent> {
        let mut children = self.status_children();
        if !self.has_extension_widget(false) {
            children.push(spacer(1));
        }
        children
    }

    /// The extension widgets with `placement: "belowEditor"`, drawn between the editor and the footer.
    fn below_children(&self) -> Vec<SharedComponent> {
        self.extension_widget_rows(true)
    }

    /// Whether a widget container holds a child, which is the original's `widgets.size() != 0`.
    ///
    /// A factory widget counts only when an extension runtime can answer for it: a host without one
    /// (the test driver) has no frame to draw it in, and counting it would take a row from the
    /// composer for a widget that draws nothing (`a_factory_widget_does_not_take_a_row_from_the_composer`).
    fn has_extension_widget(&self, below: bool) -> bool {
        self.extension_ui.widgets_on(below).next().is_some()
            || (self.extensions.is_some()
                && self.extension_ui.factory_widgets_on(below).next().is_some())
    }

    /// One side's widget container: line widgets and factory widgets, in key order.
    ///
    /// The original keeps both forms in one map keyed by name, so a factory and a line widget are
    /// ordered together rather than in two blocks; the port's widget rows are sorted by key, and the
    /// factory rows join that order.
    fn extension_widget_rows(&self, below: bool) -> Vec<SharedComponent> {
        let mut rows: Vec<(String, SharedComponent)> = Vec::new();
        for widget in self.extension_ui.widgets_on(below) {
            for row in widget_rows(widget) {
                rows.push((widget.key.clone(), row));
            }
        }
        if let Some(extensions) = self.extensions.as_ref() {
            for widget in self.extension_ui.factory_widgets_on(below) {
                rows.push((
                    widget.key.clone(),
                    crate::modes::interactive::components::extension_widget::factory_widget_component(
                        Arc::clone(extensions),
                        &widget.key,
                    ),
                ));
            }
        }
        rows.sort_by(|left, right| left.0.cmp(&right.0));
        rows.into_iter().map(|(_, row)| row).collect()
    }

    /// The selector when one is mounted, the editor otherwise.
    fn editor_slot(&self) -> SharedComponent {
        // A selector takes the editor's place; otherwise the slot is the mode's stable editor
        // component, which forwards to the built-in editor when no extension installed one.
        self.selector
            .as_ref()
            .map_or_else(|| Rc::clone(&self.editor_slot), Rc::clone)
    }

    /// Re-applies the settings the fullscreen renderer holds in its own state: a no-op in regular
    /// mode, which has neither a layout root nor wheel scrolling.
    fn apply_fullscreen_settings(&self, settings: &dyn SettingsMenuSettings) {
        if let Some(layout) = &self.layout {
            layout.apply_settings(self.tui.as_ref(), settings);
        }
    }

    /// Closes whatever selector is mounted and focuses the editor again.
    fn close_selector(&mut self) {
        self.selector = None;
        self.model_selector = None;
        self.redraw();
        self.tui.set_focus(Some(Rc::clone(&self.editor_slot)));
    }

    /// The login dialog the flow talks to, if one is mounted.
    fn auth_dialog(&self) -> Option<std::cell::RefMut<'_, LoginDialogComponent>> {
        let dialog = self.auth_dialog.as_ref()?;
        Some(dialog.borrow_mut())
    }

    /// Restores the login dialog after a prompt selector replaced it, `restoreDialog`.
    fn restore_auth_dialog(&mut self) {
        let Some(dialog) = self.auth_dialog.as_ref().map(Rc::clone) else {
            return;
        };
        let component: SharedComponent = dialog;
        self.selector = Some(Rc::clone(&component));
        self.redraw();
        self.tui.set_focus(Some(component));
    }

    /// Shows one `AuthPrompt` and arranges for the answer to reach the flow.
    ///
    /// A select is the original's `showAuthSelect`: a full selector replaces the dialog and the dialog
    /// comes back once a row is chosen. Text, secret and manual-code prompts are the dialog's own input,
    /// whose value the loop forwards.
    fn mount_auth_prompt(
        &mut self,
        prompt: AuthPrompt,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    ) -> bool {
        self.pending_auth_reply = Some(reply);
        match prompt {
            AuthPrompt::Select { message, options } => {
                let labels: Vec<String> =
                    options.iter().map(|option| option.label.clone()).collect();
                self.pending_prompt_options = options;
                *self.pending_prompt_choice.borrow_mut() = None;
                let choice = Rc::clone(&self.pending_prompt_choice);
                let cancel = Rc::clone(&self.pending_prompt_choice);
                let selector = ExtensionSelectorComponent::new(
                    &message,
                    labels,
                    Box::new(move |label| *choice.borrow_mut() = Some(label.to_owned())),
                    Box::new(move || *cancel.borrow_mut() = Some(String::new())),
                    ExtensionSelectorOptions::default(),
                );
                let component = Rc::new(RefCell::new(selector)) as SharedComponent;
                self.selector = Some(Rc::clone(&component));
                self.redraw();
                self.tui.set_focus(Some(component));
                true
            }
            AuthPrompt::ManualCode {
                message,
                placeholder: _,
            } => {
                let Some(mut dialog) = self.auth_dialog() else {
                    return false;
                };
                let receiver = dialog.show_manual_input(&message);
                drop(dialog);
                self.pending_dialog_input = Some(receiver);
                true
            }
            AuthPrompt::Text {
                message,
                placeholder,
            }
            | AuthPrompt::Secret {
                message,
                placeholder,
            } => {
                let Some(mut dialog) = self.auth_dialog() else {
                    return false;
                };
                let receiver = dialog.show_prompt(&message, placeholder.as_deref());
                drop(dialog);
                self.pending_dialog_input = Some(receiver);
                true
            }
        }
    }

    /// `getStartupExpansionState`'s toggle: every header and listing block follows the flag.
    ///
    /// The blocks are `ExpandableText`s, so this is one `set_expanded` each; the components not of
    /// that type (a spacer, the silenced empty text) are left alone.
    fn set_startup_expanded(&mut self, expanded: bool) {
        self.startup_expanded.set(expanded);
        for child in self.header.iter().chain(self.resources.iter()) {
            if let Some(block) = child
                .borrow_mut()
                .as_any_mut()
                .downcast_mut::<crate::modes::interactive::header::ExpandableText>(
            ) {
                block.set_expanded(expanded);
            }
        }
    }

    /// Subscribes the update channel to `session`'s events, replacing any previous subscription.
    fn attach_events(&mut self, session: &AgentSession) {
        let updates = self.updates.clone();
        self.subscription = Some(session.subscribe(move |event| {
            let _ = updates.send(Update::Event(Box::new(event.clone())));
        }));
    }

    /// Re-attaches the transcript, footer and completion to a session the runtime replaced.
    fn rebind(&mut self, session: AgentSession, theme: Arc<Theme>) {
        self.viewport = ChatViewport::with_cwd(session.store().cwd());
        self.viewport.restore(&session.store().branch());
        self.footer = Rc::new(RefCell::new(SessionFooter::with_theme(
            session.clone(),
            Arc::new(FooterDataProvider::new(session.store().cwd())),
            Arc::clone(&theme),
        )));
        self.attach_events(&session);
        // The replacement emits its own `session_start`, with `new`/`resume`/`fork` as the reason and
        // the previous file when there was one. The original fires it from `bindExtensions`, once per
        // session; dispatching only at startup left an extension's `session_start` handler running
        // against the session the user had already left - a goal widget or a status line set up once,
        // never again - and its `session_shutdown` had no matching start.
        spawn_session_start(session.clone());
        self.completion_session = session;
        self.selector = None;
        self.model_selector = None;
        self.sections.clear();
        // The changelog and the update notices belonged to the transcript that just went away; the
        // original shows its startup notices once, and a replacement session starts without them.
        self.changelog.clear();
        self.notices.clear();
        self.status = None;
        self.footer_leaf = None;
        self.editor
            .borrow_mut()
            .editor_mut()
            .set_autocomplete_provider(Box::new(completion_provider(
                &self.completion_session,
                self.completion_settings.as_deref(),
            )));
        self.redraw();
    }

    /// Draws an extension-injected message the session just appended, if it is one.
    ///
    /// A `custom_message` entry reaches the renderer as an id; the store's branch holds the row the
    /// extension wrote, which is where `custom_type`, `content` and `display` come from.
    fn render_appended_custom_message(&mut self, entry_id: &str) {
        use crate::session_manager::SessionEntry as StoreEntry;
        let Some(entry) = self
            .completion_session
            .store()
            .branch_entries()
            .into_iter()
            .find(|entry| entry.id() == entry_id)
        else {
            return;
        };
        // `dpi.appendEntry(type, data)`: TUI-only content, drawn by the entry renderer registered for
        // its type. It carries no message body, so the renderer is the only thing that can draw it.
        if let StoreEntry::Custom {
            custom_type, data, ..
        } = &entry
        {
            // The renderer is handed the entry (`entry.customType`, `entry.data`), the same object
            // the original's `registerEntryRenderer` documents.
            let mut payload = dpi_ai_core::JsonObject::new();
            payload.insert("type", dpi_ai_core::JsonValue::from("custom"));
            payload.insert(
                "customType",
                dpi_ai_core::JsonValue::from(custom_type.clone()),
            );
            payload.insert("data", data.clone().unwrap_or(dpi_ai_core::JsonValue::Null));
            let tree = self.extensions.as_ref().and_then(|runtime| {
                runtime.render_extension(
                    "entry",
                    custom_type,
                    &dpi_ai_core::JsonValue::Object(payload),
                    &dpi_ai_core::JsonValue::Object(dpi_ai_core::JsonObject::new()),
                )
            });
            self.viewport.push_custom_entry(custom_type.clone(), tree);
            return;
        }
        let StoreEntry::CustomMessage {
            custom_type,
            content,
            details,
            display,
            ..
        } = entry
        else {
            return;
        };
        if !display {
            return;
        }
        let text = match &content {
            dpi_ai_core::JsonValue::String(text) => text.clone(),
            dpi_ai_core::JsonValue::Array(parts) => parts
                .iter()
                .filter(|&part| {
                    part.get("type").and_then(dpi_ai_core::JsonValue::as_str) == Some("text")
                })
                .map(|part| {
                    part.get("text")
                        .and_then(dpi_ai_core::JsonValue::as_str)
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        // `registerMessageRenderer`: the extension draws the row when it registered one for this
        // type. The answer is the tree, not lines, so a resize re-renders at the new width.
        // The renderer is handed the message object itself (`message.customType`, `message.content`,
        // `message.details`), not the text this row falls back to. A plain string is stored as one
        // text block, so it is unwrapped again: a renderer that concatenates `message.content`
        // would otherwise print `[object Object]`.
        let body = match &content {
            dpi_ai_core::JsonValue::Array(blocks) if blocks.len() == 1 => {
                match blocks[0]
                    .get("type")
                    .and_then(dpi_ai_core::JsonValue::as_str)
                {
                    Some("text") => blocks[0]
                        .get("text")
                        .cloned()
                        .unwrap_or_else(|| content.clone()),
                    _ => content.clone(),
                }
            }
            _ => content.clone(),
        };
        let mut message = dpi_ai_core::JsonObject::new();
        message.insert("role", dpi_ai_core::JsonValue::from("custom"));
        message.insert(
            "customType",
            dpi_ai_core::JsonValue::from(custom_type.clone()),
        );
        message.insert("content", body);
        message.insert("display", dpi_ai_core::JsonValue::Bool(true));
        if let Some(details) = details {
            message.insert("details", details.clone());
        }
        let tree = self.extensions.as_ref().and_then(|runtime| {
            runtime.render_extension(
                "message",
                &custom_type,
                &dpi_ai_core::JsonValue::Object(message),
                &dpi_ai_core::JsonValue::Object(dpi_ai_core::JsonObject::new()),
            )
        });
        self.viewport.push_custom_message(custom_type, text, tree);
    }

    /// Mounts the retry countdown in the editor's indicator slot, `showStatusIndicator(retry)`.
    fn mount_retry_indicator(&mut self, attempt: u32, max_attempts: u32, delay_ms: u64) {
        use crate::modes::interactive::components::status_indicator::{
            RetryProgress, RetryStatusIndicator,
        };
        let now = epoch_ms() as u64;
        let indicator = Rc::new(RefCell::new(RetryStatusIndicator::new(
            Some(self.tui.render_handle()),
            RetryProgress {
                attempt,
                max_attempts,
                delay_ms,
            },
        )));
        indicator.borrow().indicator().borrow_mut().start(now);
        self.editor
            .borrow_mut()
            .set_working_status_indicator(Some(indicator.borrow().indicator()));
        // The loader the editor was showing is gone with the slot: forget its animation so a later
        // frame rebuilds it rather than ticking an unmounted component.
        self.working_indicator = None;
        self.working_options = None;
        self.retry_indicator = Some(indicator);
        self.retry_tick_ms = now;
    }

    /// Mounts the compaction spinner, `showStatusIndicator(new CompactionStatusIndicator(...))`.
    fn mount_compaction_indicator(
        &mut self,
        reason: crate::core::agent_session::config::CompactionReason,
    ) {
        use crate::core::agent_session::config::CompactionReason;
        use crate::modes::interactive::components::status_indicator::{
            CompactionStatusReason, compaction_indicator,
        };
        // The session's reason and the indicator's are the same three cases under different names.
        let reason = match reason {
            CompactionReason::Manual => CompactionStatusReason::Manual,
            CompactionReason::Threshold => CompactionStatusReason::Threshold,
            CompactionReason::Overflow => CompactionStatusReason::Overflow,
        };
        let now = epoch_ms() as u64;
        let mut indicator = compaction_indicator(Some(self.tui.render_handle()), reason, None);
        indicator.start(now);
        let indicator = Rc::new(RefCell::new(indicator));
        self.editor
            .borrow_mut()
            .set_working_status_indicator(Some(Rc::clone(&indicator)));
        self.working_indicator = None;
        self.working_options = None;
        self.compaction_indicator = Some(indicator);
    }

    /// Clears the compaction spinner, `clearStatusIndicator("compaction")`.
    fn clear_retry_indicator(&mut self) {
        if let Some(indicator) = self.retry_indicator.take() {
            indicator.borrow_mut().dispose();
            self.editor.borrow_mut().set_working_status_indicator(None);
            self.needs_redraw = true;
        }
    }

    /// Clears the compaction spinner, `clearStatusIndicator("compaction")`.
    fn clear_compaction_indicator(&mut self) {
        if let Some(indicator) = self.compaction_indicator.take() {
            indicator.borrow_mut().dispose();
            self.editor.borrow_mut().set_working_status_indicator(None);
            self.needs_redraw = true;
        }
    }

    /// Drain every message the agent thread has sent and request a frame if anything changed.
    fn drain(&mut self, updates: &std::sync::mpsc::Receiver<Update>) -> bool {
        let mut changed = false;
        let mut footer_changed = false;
        while let Ok(update) = updates.try_recv() {
            match update {
                Update::Event(event) => {
                    // `entry_appended` names the entry, not its content: a `custom_message` an
                    // extension injected is looked up in the store and drawn the way the original's
                    // `addMessageToChat` draws it. Only `display: true` ones are shown.
                    if let AgentSessionEvent::EntryAppended { entry_id } = &*event {
                        self.render_appended_custom_message(entry_id);
                    }
                    // `auto_retry_start` / `auto_retry_end`: the wait before a retry is the editor's
                    // status indicator, counting down, and replaces the working loader.
                    match &*event {
                        AgentSessionEvent::AutoRetryStart {
                            attempt,
                            max_attempts,
                            delay_ms,
                            ..
                        } => {
                            self.mount_retry_indicator(
                                *attempt,
                                *max_attempts,
                                delay_ms.get().max(0.0) as u64,
                            );
                        }
                        AgentSessionEvent::AutoRetryEnd { .. } => self.clear_retry_indicator(),
                        // `compaction_start` / `compaction_end`: the spinner replaces the loader,
                        // and nothing is written into the transcript.
                        AgentSessionEvent::CompactionStart { reason, .. } => {
                            self.mount_compaction_indicator(*reason);
                        }
                        AgentSessionEvent::CompactionEnd { .. } => {
                            self.clear_compaction_indicator()
                        }
                        _ => {}
                    }
                    footer_changed |= matches!(
                        event.as_ref(),
                        AgentSessionEvent::EntryAppended { .. }
                            | AgentSessionEvent::SessionInfoChanged { .. }
                            | AgentSessionEvent::ThinkingLevelChanged { .. }
                            | AgentSessionEvent::AgentEnd(_)
                            | AgentSessionEvent::AgentSettled { .. }
                            | AgentSessionEvent::CompactionEnd { .. }
                    );
                    changed |= self.viewport.on_event(&event);
                }
                Update::Refused(message) => {
                    self.viewport.push_error(format!("Error: {message}"));
                    footer_changed = true;
                    changed = true;
                }
                Update::InfoPair { accent, muted } => {
                    self.viewport.push_info_pair(accent, muted);
                    changed = true;
                }
                Update::Line(kind, message) => {
                    match kind {
                        // `showStatus`: a dim line under a blank spacer, replaced rather than
                        // appended when another status follows.
                        LineKind::Status => self.viewport.push_extension_status(message),
                        LineKind::Accent => self.viewport.push_accent_notice(message),
                        LineKind::Warning => {
                            self.viewport.push_warning(format!("Warning: {message}"));
                        }
                        LineKind::Error => self.viewport.push_error(format!("Error: {message}")),
                    }
                    footer_changed = true;
                    changed = true;
                }
                Update::ExtensionFailure { message, stack } => {
                    // `showExtensionError`: the message row and the stack under it, which is why
                    // this does not go through `LineKind::Error` - that adds `Error: ` and a
                    // leading spacer the original does not draw here.
                    self.viewport.push_extension_failure(message, stack);
                    footer_changed = true;
                    changed = true;
                }
                Update::Section { title, body, frame } => {
                    // `/hotkeys` prints the user's bindings, and they live in this thread's
                    // keybindings manager: the command itself runs on the agent thread, whose
                    // manager is a fresh default - which is why every key came out empty. The body
                    // is rebuilt here, where the loaded bindings are.
                    let body = if title == crate::modes::interactive::commands::hotkeys::TITLE {
                        crate::modes::interactive::commands::hotkeys::markdown()
                    } else {
                        body
                    };
                    self.sections.push(section_component(&title, &body, frame));
                    changed = true;
                }
                Update::Status(message) => {
                    self.viewport.push_info(message);
                    footer_changed = true;
                    changed = true;
                }
                Update::VersionNotice(release) => {
                    let theme = current_theme();
                    self.notices.extend(
                        crate::modes::interactive::startup_notices::version_notice_components(
                            &release,
                            dpi_tui::terminal_image::capabilities().hyperlinks,
                            &theme,
                            crate::config::DEFAULT_APP_NAME,
                        ),
                    );
                    changed = true;
                }
                Update::PackageNotices(packages) => {
                    let theme = current_theme();
                    self.notices.extend(
                        crate::modes::interactive::startup_notices::package_notice_components(
                            &packages,
                            &theme,
                            crate::config::DEFAULT_APP_NAME,
                        ),
                    );
                    changed = true;
                }
                Update::Prompted(text) => {
                    self.editor.borrow_mut().editor_mut().add_to_history(&text);
                }
                Update::OpenSelector(selector) => {
                    self.pending_selector = Some(selector);
                    changed = true;
                }
                Update::SessionReplaced(session) => {
                    let theme = current_theme();
                    *self.editor_theme.borrow_mut() = Arc::clone(&theme);
                    self.rebind(session, theme);
                    footer_changed = true;
                    changed = true;
                }
                Update::EditorText(text) => {
                    if self.editor.borrow().editor().get_text().trim().is_empty() {
                        self.editor.borrow_mut().editor_mut().set_text(&text);
                    }
                    changed = true;
                }
                Update::EasterEgg(egg) => {
                    let component: SharedComponent = match egg {
                        slash::EasterEgg::Armin => Rc::new(RefCell::new(
                            crate::modes::interactive::components::armin::ArminComponent::new(),
                        )),
                        slash::EasterEgg::DementedElves => Rc::new(RefCell::new(
                            crate::modes::interactive::components::earendil_announcement::EarendilAnnouncementComponent::new(None),
                        )),
                    };
                    self.sections.push(component);
                    changed = true;
                }
                Update::Share => {
                    self.pending_share = true;
                    changed = true;
                }
                Update::Bug(hint) => {
                    self.pending_bug = Some(hint);
                    changed = true;
                }
                Update::BugSummary(result) => {
                    // Parked rather than resumed here: `drain` runs under a `RefCell` borrow of the
                    // state the flow host needs, and the loop resumes it once that borrow is gone.
                    self.pending_bug_summary = Some(result);
                    changed = true;
                }
                Update::ExtensionDialog {
                    kind,
                    request,
                    reply,
                } => {
                    // Parked rather than mounted here: `drain` runs under a borrow of the state the
                    // dialog's callbacks need, and the loop mounts it once that borrow is gone.
                    self.pending_extension_dialog = Some(ExtensionDialog {
                        kind,
                        request: serde_json::from_str(&request)
                            .unwrap_or(dpi_ai_core::JsonValue::Null),
                        reply,
                    });
                    changed = true;
                }
                Update::Refresh => {
                    footer_changed = true;
                    changed = true;
                }
                Update::LogoutProviders(result) => {
                    self.pending_logout = Some(result);
                    changed = true;
                }
                Update::AuthEvent(event) => {
                    if let Some(mut dialog) = self.auth_dialog() {
                        match event {
                            AuthEvent::AuthUrl { url, instructions } => {
                                dialog.show_auth(&url, instructions.as_deref());
                            }
                            AuthEvent::DeviceCode {
                                user_code,
                                verification_uri,
                                open_browser_on_confirm,
                                copy_code_on_confirm,
                                ..
                            } => {
                                dialog.show_device_code(
                                    crate::modes::interactive::components::login_dialog::OAuthDeviceCodeInfo {
                                        user_code,
                                        verification_uri,
                                        open_browser_on_confirm,
                                        copy_code_on_confirm,
                                    },
                                );
                                dialog.show_waiting("Waiting for authentication...");
                            }
                            AuthEvent::Info { message, links } => {
                                dialog.show_info(&message, &links, false);
                            }
                            AuthEvent::Progress { message } => dialog.show_progress(&message),
                        }
                        changed = true;
                    }
                }
                Update::AuthPrompt { prompt, reply } => {
                    changed |= self.mount_auth_prompt(prompt, reply);
                }
                Update::AuthFinished {
                    provider_id,
                    provider_name,
                    auth_type,
                    result,
                } => {
                    self.pending_auth_reply = None;
                    self.pending_dialog_input = None;
                    match result {
                        Err(message) => {
                            if message == auth_menu::LOGIN_CANCELLED {
                                self.pending_login = self.login_context.take().map(|context| {
                                    (
                                        auth_menu::auth_type_step(
                                            &context.all,
                                            context.scoped.as_deref(),
                                        ),
                                        LoginContext {
                                            from_auth_type: false,
                                            ..context
                                        },
                                    )
                                });
                            } else {
                                self.viewport.push_info(auth_menu::login_failed(
                                    &provider_name,
                                    auth_type,
                                    &message,
                                ));
                            }
                            self.close_selector();
                        }
                        Ok(LoginOutcome::Ambient) => {
                            if let Some(mut dialog) = self.auth_dialog() {
                                let method = self
                                    .login_context
                                    .as_ref()
                                    .and_then(|context| {
                                        context.all.iter().find(|option| {
                                            option.row.id == provider_id
                                                && option.row.auth_type == auth_type
                                        })
                                    })
                                    .and_then(|option| option.row.method_name.clone())
                                    .unwrap_or_else(|| "Authentication".to_owned());
                                dialog.show_info(
                                    &format!(
                                        "{method} is configured outside {}.",
                                        crate::config::DEFAULT_APP_NAME
                                    ),
                                    &[],
                                    true,
                                );
                            }
                        }
                        Ok(LoginOutcome::Committed) => {
                            self.close_selector();
                            self.viewport
                                .push_info(auth_menu::login_succeeded(&provider_name, auth_type));
                        }
                    }
                    self.login_context = None;
                    self.pending_login_cancel = None;
                    self.auth_dialog = None;
                    footer_changed = true;
                    changed = true;
                }
                Update::BashStarted {
                    command,
                    exclude_from_context,
                    cancel,
                } => {
                    self.bash_command = command.clone();
                    self.bash_excluded = exclude_from_context;
                    self.bash_cancel = Some(cancel);
                    self.bash.start(&command, exclude_from_context, 0);
                    changed = true;
                }
                Update::BashChunk(chunk) => {
                    self.bash.append_output(&chunk);
                    changed = true;
                }
                Update::BashFinished {
                    exit_code,
                    cancelled,
                    truncated,
                    full_output_path,
                    full_output_error,
                } => {
                    self.bash_cancel = None;
                    let output = self
                        .bash
                        .component()
                        .map(|component| {
                            component
                                .borrow_mut()
                                .as_any_mut()
                                .downcast_mut::<crate::modes::interactive::components::bash_execution::BashExecution>()
                                .map(|execution| execution.output())
                                .unwrap_or_default()
                        })
                        .unwrap_or_default();
                    let timestamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.as_millis() as f64)
                        .unwrap_or(0.0);
                    self.viewport
                        .push_bash(crate::messages::BashExecutionMessage {
                            command: std::mem::take(&mut self.bash_command),
                            output,
                            exit_code: exit_code.map(i64::from),
                            cancelled,
                            truncated,
                            full_output_path,
                            full_output_error,
                            timestamp: dpi_ai_core::JsNumber::new(timestamp),
                            exclude_from_context: self.bash_excluded,
                        });
                    self.bash.take();
                    changed = true;
                }
                Update::TreeNavigated(branch, editor_text) => {
                    self.viewport.replace_branch(&branch);
                    if let Some(text) = editor_text
                        && self.editor.borrow().editor().get_text().trim().is_empty()
                    {
                        self.editor.borrow_mut().editor_mut().set_text(&text);
                    }
                    self.status = Some("Navigated to selected point".to_owned());
                    footer_changed = true;
                    changed = true;
                }
                Update::Reloaded(themes, configured) => {
                    // `/reload` disposes the components the startup pass added: the original's
                    // `showLoadedResources` runs over the same notice block, so the fd and tmux
                    // warnings are replaced rather than kept below the reload status. The spacer
                    // bookkeeping starts over with them.
                    self.viewport.clear_notices();
                    self.managed_tool_status_started = false;
                    let result = set_registered_themes(themes).and_then(|()| {
                        let name =
                            resolve_theme_setting(configured.as_deref(), get_terminal_theme())
                                .unwrap_or_else(|| "system".to_owned());
                        set_theme(&name, false).error.map_or(Ok(()), Err)
                    });
                    let theme = current_theme();
                    *self.editor_theme.borrow_mut() = Arc::clone(&theme);
                    self.footer.borrow_mut().set_theme(theme);
                    self.editor
                        .borrow_mut()
                        .editor_mut()
                        .set_autocomplete_provider(Box::new(completion_provider(
                            &self.completion_session,
                            self.completion_settings.as_deref(),
                        )));
                    // `showStatus`: a dim line in the chat, not the editor's status slot, and one that
                    // replaces the previous status when nothing else was added in between. A theme
                    // failure is `showError`'s line instead.
                    match result {
                        Ok(()) => self.viewport.push_extension_status(
                            crate::modes::interactive::commands::reload::RELOADED.to_owned(),
                        ),
                        Err(error) => self
                            .viewport
                            .push_error(format!("Theme reload failed: {error}")),
                    }
                    footer_changed = true;
                    changed = true;
                }
                Update::ModelsRefreshed(result, generation) => {
                    if let Some(selector) = &self.model_selector
                        && generation == self.selector_generation
                    {
                        selector
                            .borrow_mut()
                            .apply_refresh_result(result.clone(), false);
                        changed = true;
                    }
                    if let Some(selector) = &self.scoped_selector
                        && generation == self.scoped_generation
                    {
                        let (message, kind) = scoped_refresh_status(&result);
                        selector.borrow_mut().set_refresh_status(&message, kind);
                        changed = true;
                    }
                }
            }
        }
        if footer_changed {
            self.footer.borrow_mut().refresh();
            // The footer's usage scan is cached on the entry count and leaf id, so a message whose
            // *usage* changed without changing either (a partial assistant that then reports its
            // figures) would render the earlier estimate. The original recomputes the figure at these
            // refresh points; dropping the cache is what does that here.
            self.footer.borrow_mut().invalidate();
            changed = true;
        }
        if changed {
            self.redraw();
        }
        changed
    }
}

/// One spacer row, the original's `new Spacer(1)`.
fn spacer(lines: usize) -> SharedComponent {
    Rc::new(RefCell::new(dpi_tui::components::basic::Spacer::new(lines))) as SharedComponent
}

/// An extension widget's rows, capped at the original's `MAX_WIDGET_LINES`.
///
/// A widget over the cap ends with the same truncation note the original appends, so a long widget
/// says it is long instead of silently losing its tail.
fn widget_rows(widget: &crate::modes::interactive::extension_ui::Widget) -> Vec<SharedComponent> {
    use crate::modes::interactive::extension_ui::MAX_WIDGET_LINES;
    let theme = current_theme();
    let mut rows: Vec<SharedComponent> = widget
        .lines
        .iter()
        .take(MAX_WIDGET_LINES)
        .map(|line| {
            Rc::new(RefCell::new(dpi_tui::components::basic::Text::new(
                line.clone(),
                1,
                0,
                None,
            ))) as SharedComponent
        })
        .collect();
    if widget.lines.len() > MAX_WIDGET_LINES {
        rows.push(Rc::new(RefCell::new(dpi_tui::components::basic::Text::new(
            theme.fg("muted", "... (widget truncated)"),
            1,
            0,
            None,
        ))) as SharedComponent);
    }
    rows
}

/// The process entry point for a caller with no runtime: builds one and drives [`run`].
pub fn main(args: Vec<String>) -> i32 {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(run_cli(args)),
        Err(error) => {
            eprintln!("cannot start the agent runtime: {error}");
            1
        }
    }
}

/// Parse, then either print help/version or start the TUI.
///
/// Async so the CLI entry point, which already runs inside a runtime, can await it directly: a
/// second `block_on` from inside a runtime panics.
pub async fn run_cli(args: Vec<String>) -> i32 {
    let mut parsed = parse_args(&args);
    if parsed.help == Some(true) {
        let color = if std::io::stdout().is_terminal() {
            ColorSupport::Ansi
        } else {
            ColorSupport::None
        };
        if print_help(None, &ArgsConfig::defaults(), color).is_err() {
            return 1;
        }
        return 0;
    }
    if parsed.version == Some(true) {
        use std::io::Write;
        if writeln!(std::io::stdout(), "{}", crate::config::MIRRORED_VERSION).is_err() {
            return 1;
        }
        return 0;
    }
    let mut exit = 0;
    for diagnostic in &parsed.diagnostics {
        eprintln!("{}", diagnostic.message);
        if diagnostic.kind == ArgsDiagnosticKind::Error {
            exit = 1;
        }
    }
    if exit != 0 {
        return exit;
    }

    if parsed.resume.unwrap_or(false)
        && !parsed.no_session.unwrap_or(false)
        && parsed.fork.is_none()
        && parsed.session.is_none()
    {
        if !std::io::stdin().is_terminal() {
            eprintln!("The session picker requires an interactive terminal");
            return 1;
        }
        let cwd = match std::env::current_dir() {
            Ok(cwd) => cwd.to_string_lossy().into_owned(),
            Err(error) => {
                eprintln!("cannot read the working directory: {error}");
                return 1;
            }
        };
        let agent_dir = crate::config::get_agent_dir(&crate::config::PackageInfo::defaults());
        let Some(path) = pick_session(&cwd, parsed.session_dir.as_deref(), &agent_dir) else {
            return 0;
        };
        parsed.session = Some(path);
        parsed.resume = None;
    }

    match build_session(&parsed).await {
        Ok((assembly, store, targets)) => {
            if let Some(message) = &assembly.model_fallback_message {
                eprintln!("{message}");
            }
            // The runtime's diagnostics: a `--model` that matched nothing, a `--provider` with no
            // model, or a fallback. Printed before the alternate screen, where the user can read them.
            for diagnostic in &assembly.services.diagnostics {
                use crate::core::agent_session_services::DiagnosticLevel;
                match diagnostic.level {
                    DiagnosticLevel::Error => eprintln!("Error: {}", diagnostic.message),
                    DiagnosticLevel::Warning => eprintln!("Warning: {}", diagnostic.message),
                    DiagnosticLevel::Info => eprintln!("{}", diagnostic.message),
                }
            }
            // A failed extension load is an error, and the original refuses to start a session over
            // one: the diagnostics above are already on stderr, and this is the hint that names the
            // escape hatch (`-ne`). `--help` never reaches this branch, so it still prints them and
            // exits 0.
            if !assembly.extensions.load_errors().is_empty() {
                eprintln!("Hint: Start without extensions using \"dpi -ne\".");
                return 1;
            }
            let resources = Arc::clone(&assembly.resources);
            let settings = Arc::clone(&assembly.settings);
            if let Err(error) = set_registered_themes(resources.themes()) {
                eprintln!("{error}");
            }
            let configured = parsed.use_theme.clone().or_else(|| settings.theme());
            let name = resolve_theme_setting(configured.as_deref(), get_terminal_theme())
                .unwrap_or_else(|| "system".to_owned());
            if let Some(error) = set_theme(&name, false).error {
                eprintln!("{error}");
            }
            let agent_dir = crate::config::get_agent_dir(&crate::config::PackageInfo::defaults());
            let slot = Arc::new(SessionSlot::new(Arc::clone(&store.0)));
            let diagnostics = assembly.services.diagnostics.clone();
            let session_runtime = Arc::new(AgentSessionRuntime::new(
                assembly.session.clone(),
                targets as Arc<dyn SessionTargets>,
                assembly.services,
                runtime_dependencies(&parsed, Arc::clone(&slot), &agent_dir),
                diagnostics,
                assembly.model_fallback_message.clone(),
            ));
            match run_with(
                assembly.session,
                Box::new(ProcessTerminal::new()),
                initial_text(&parsed),
                parsed.verbose.unwrap_or(false),
                Some(session_runtime.with_services(|services| Arc::clone(&services.model_runtime))),
                Some(settings),
                Some(resources),
                Some(store),
                Some(Arc::clone(&slot)),
                Some(session_runtime),
                Some(Arc::clone(&assembly.extensions)),
                Some(Arc::clone(&assembly.stream)),
                parsed.tui_mode,
            ) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{error}");
                    1
                }
            }
        }
        Err(error) => {
            // A startup failure never becomes a fabricated assistant answer. It is shown in the TUI
            // when a terminal is attached and on stderr otherwise.
            if std::io::stderr().is_terminal() {
                run_startup_error(&error);
            } else {
                eprintln!("{error}");
            }
            1
        }
    }
}

/// The prompt from positional arguments, which interactive mode puts in the editor rather than
/// sending behind the user's back.
fn initial_text(args: &Args) -> String {
    let mut parts = args.messages.clone();
    parts.extend(args.file_args.iter().map(|file| format!("@{file}")));
    parts.join(" ").trim().to_owned()
}

/// The parts of a built session the interactive host keeps; a replacement rebuilds all of them.
struct SessionAssembly {
    session: AgentSession,
    services: AgentSessionServices,
    settings: Arc<AppSettings>,
    resources: Arc<AppResources>,
    /// The extensions this session loaded, for the report `/bug` files.
    extensions: Arc<ExtensionRuntimeBinding>,
    /// The transport the session's own turns use, which `/bug`'s summary shares.
    stream: Arc<dyn StreamFn>,
    /// Why the session started on a different model than the one it was saved with, if it did.
    model_fallback_message: Option<String>,
}

/// Build the real session: settings, store, services, tools, prompt and transport.
async fn build_session(
    args: &Args,
) -> Result<(SessionAssembly, Arc<AppStore>, Arc<AppTargets>), String> {
    let requested_cwd = std::env::current_dir()
        .map_err(|error| format!("cannot read the working directory: {error}"))?
        .to_string_lossy()
        .into_owned();
    let agent_dir = crate::config::get_agent_dir(&crate::config::PackageInfo::defaults());
    let store = Arc::new(AppStore::new(Arc::new(create_session_store(
        args,
        &requested_cwd,
        &agent_dir,
    )?)));
    let cwd = store.0.cwd();
    let targets = Arc::new(AppTargets {
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        cwd: cwd.clone(),
        session_dir: store.0.session_dir(),
        persisted: store.0.is_persisted(),
        session_file: store.0.session_file(),
    });
    let assembly = assemble(
        args,
        &cwd,
        &agent_dir,
        Arc::clone(&targets) as Arc<dyn SessionTargets>,
        crate::extensions::SessionStartReason::Startup,
        None,
    )
    .await?;
    Ok((assembly, store, targets))
}

/// The runtime an MCP server's long-lived work runs on.
///
/// The interactive mode drives the UI on a current-thread runtime whose frame loop blocks in a
/// `std::thread::sleep`, so a task spawned onto it is never polled after the first frame: connections
/// stayed `starting` and their tools never registered. A server handshake, a reconnect and a token
/// refresh all outlive a frame, so the host gets a small runtime of its own instead.
fn mcp_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("dpi-mcp")
            .build()
            .expect("the MCP runtime starts")
    })
}

/// Builds a session over an existing store.
///
/// This is the body the first session and every `/new`, `/fork`, `/resume` and `/import` share: settings,
/// resources and a transport are rebuilt for `cwd`, and the transcript comes from `targets`.
async fn assemble(
    args: &Args,
    cwd: &str,
    agent_dir: &str,
    targets: Arc<dyn SessionTargets>,
    start_reason: crate::extensions::SessionStartReason,
    previous_session_file: Option<String>,
) -> Result<SessionAssembly, String> {
    let settings = AppSettings::shared(
        Path::new(&cwd),
        Path::new(&agent_dir),
        args.project_trust_override.unwrap_or(true),
    );
    let resources = AppResources::load(
        cwd,
        agent_dir,
        args.project_trust_override.unwrap_or(true),
        args,
    )
    .await?;
    let mut extension_paths = resources.extension_paths();
    // `builtin:` paths: the two this build implements are appended to the tool set below, and the two
    // it does not are reported here instead of as an unknown name.
    let builtin_gaps = crate::extensions::builtin::take_builtin_paths(&mut extension_paths);
    let extensions = Arc::new(ExtensionRuntimeBinding::from_paths(
        Path::new(&cwd),
        crate::extensions::ExtensionMode::Tui,
        &extension_paths,
    ));
    resources.bind_extensions(Arc::clone(&extensions));
    // The transcript an extension reads and writes, bound before the session exists: `session_start`
    // runs at construction, and that is when an extension restores what it appended last time. The
    // session is attached below, which is what lets an append be drawn without a turn ending.
    let session_handle =
        crate::core::extensions::session_access::SessionHandle::new(Arc::clone(targets.store()));
    extensions.bind_session(Arc::clone(&session_handle)
        as Arc<dyn crate::core::extensions::session_access::SessionAccess>);
    // `Failed to load extension "<path>": <error>`, the original's diagnostic text. A conflict is
    // one of these, so the message shape is shared with a syntax error.
    for error in extensions.load_errors() {
        eprintln!(
            "{}",
            format_diagnostic(
                &RuntimeDiagnostic::error(format!(
                    "Failed to load extension \"{}\": {}",
                    error.path, error.error
                )),
                ColorSupport::None,
            )
        );
    }
    // A built-in this build does not implement is a warning: the session starts without it.
    for gap in &builtin_gaps {
        eprintln!(
            "{}",
            format_diagnostic(
                &RuntimeDiagnostic::warning(gap.error.clone()),
                ColorSupport::None,
            )
        );
    }
    // One credential overlay serves both the runtime's model selection and the facade's requests:
    // `auth.json` and env vars read through, and `--api-key` stays process-local.
    let credentials = Arc::new(RuntimeCredentials::new(Arc::new(AuthStorage::create(
        Some(&format!("{agent_dir}/auth.json")),
    ))));
    let providers = builtin_providers(agent_dir).await;
    let runtime = Arc::new(ModelRuntime::build(
        ModelRuntimeOptions {
            credentials: Some(Arc::clone(&credentials) as Arc<dyn CredentialStore>),
            auth_path: Some(format!("{agent_dir}/auth.json")),
            models_path: Some(Some(format!("{agent_dir}/models.json"))),
            ..ModelRuntimeOptions::default()
        },
        agent_dir,
        providers.clone(),
        Arc::new(crate::core::provider_composer::ConfigComposer::new()),
    ));
    // `bindCore`: the providers an extension registered while loading are installed now that the
    // runtime exists; a virtual model's router is a function the JSON bridge cannot carry, so it is
    // named instead of installed with no route.
    let provider_failures =
        crate::core::extensions::runtime_binding::install_queued_provider_registrations(
            &extensions,
            &runtime,
        );
    for (name, message) in provider_failures {
        eprintln!("failed to register provider \"{name}\": {message}");
    }
    // Configured keys are resolved by the composed provider at request time; only an explicit
    // `--api-key` belongs in the runtime credential overlay.
    if let Some(key) = &args.api_key {
        let provider = args
            .provider
            .clone()
            .or_else(|| {
                args.model
                    .as_deref()
                    .and_then(|model| model.split_once('/'))
                    .map(|(provider, _)| provider.to_owned())
            })
            .or_else(|| providers.first().map(|provider| provider.id.to_string()));
        if let Some(provider) = provider {
            credentials.set_runtime_api_key(&provider, key);
            runtime.credentials().set_runtime_api_key(&provider, key);
        }
    }

    let mut services = create_agent_session_services(CreateServicesOptions {
        cwd: cwd.to_owned(),
        agent_dir: Some(agent_dir.to_owned()),
        settings_manager: Arc::clone(&settings) as Arc<dyn SettingsStore>,
        model_runtime: Some(runtime),
        builtin_providers: providers.clone(),
        composer: Arc::new(crate::core::provider_composer::ConfigComposer::new()),
        model_runtime_signal: None,
        extension_flag_values: None,
        // The session binds the scripted extension runner separately.
        resource_loader: Some(Arc::new(EmptyResourceLoader)),
    })
    .await?;
    // `--flag[=value]` reaches the interactive mode's extensions the same way it reaches print and RPC:
    // before the first dispatch, so `dpi.getFlag` answers the override rather than the declared default.
    // The diagnostics go through the services' list, which is what the host already prints.
    services.diagnostics.extend(
        extensions
            .apply_flag_values(crate::cli::session_builder::extension_flag_values(args).as_ref()),
    );
    let models = Arc::new(ModelCatalogOf(Arc::clone(&services.model_runtime)));

    // `--provider`/`--model` resolve against the *composed* runtime - models.json plus whatever a
    // provider extension registered - which is the same catalogue the transport serves, so a
    // reference the print mode accepts is accepted here too. The flags win over the saved default:
    // the session resolver only falls back to it when no model was named.
    let requested =
        resolve_requested_model(args, &services.model_runtime, &mut services.diagnostics);
    let options = CreateAgentSessionOptions {
        cwd: Some(cwd.to_owned()),
        agent_dir: Some(agent_dir.to_owned()),
        model_runtime: Some(Arc::clone(&services.model_runtime)),
        model: requested.as_ref().map(|(model, _)| model.clone()),
        // `--model provider/id:high` names a thinking level; an explicit `--thinking` still wins.
        thinking_level: args
            .thinking
            .or_else(|| requested.as_ref().and_then(|(_, level)| *level)),
        tools: args.tools.clone(),
        exclude_tools: args.exclude_tools.clone(),
        no_tools: suppression(args),
        ..CreateAgentSessionOptions::default()
    };
    let resolved = resolve_session_options(
        &options,
        targets.as_ref(),
        settings.as_ref(),
        models.as_ref(),
    )
    .await?;
    // The same metadata `create_agent_session` writes, before the session reads its branch.
    for entry in &resolved.transcript_entries {
        match entry {
            PendingEntry::ModelChange { provider, model_id } => {
                targets.store().append_model_change(provider, model_id);
            }
            PendingEntry::ThinkingLevelChange { level } => {
                targets.store().append_thinking_level_change(*level);
            }
        }
    }

    // The context every built-in tool's `execute` reads, bound to the session below: `read` takes the
    // selected model's image profile from it. `ToolDefinition::direct` keeps the tool's factory.
    let tool_context =
        crate::core::tools::session_tool_context::SessionToolContextSlot::new(cwd.to_owned());
    let tool_context_factory = tool_context.context_factory();
    let mut tools: Vec<crate::core::agent_session::tools::ToolDefinition> =
        create_coding_tool_definitions_with_context(
            cwd,
            ToolsOptions::new(),
            Some(&tool_context_factory),
        )
        .into_iter()
        // `ToolDefinition::direct` alone drops the tool's `promptSnippet`, and the system prompt's
        // `<tools>` block lists snippets. Porting only the agent tool is why the interactive session
        // sent `(none)` there while the print mode listed all four - and the prompt's rules section
        // was the shorter no-guidelines form for the same reason.
        .map(crate::core::tools::tool_definition_wrapper::into_session_definition)
        .collect();
    // The transport is built before the built-in tools, because `codemode`'s `models` namespace
    // answers from the registry below: a script's classifier or image call has to take the session's
    // own credential and proxy, so the registry it gets is built with this transport.
    let stream = provider_stream(
        Arc::clone(&services.model_runtime),
        Arc::clone(&credentials) as Arc<dyn CredentialStore>,
    );
    let model_registry = Arc::new(
        crate::core::model_registry::ModelRegistry::new(Arc::clone(&services.model_runtime))
            .with_transport(Arc::clone(&stream), tokio::runtime::Handle::current()),
    );
    // The built-in extensions' tools (`codemode`, `tool_search`), registered inactive and replaced by
    // a user extension that claims one of their names. The handle they read the session through is
    // bound once the session exists.
    let builtin_actions = Arc::new(crate::extensions::builtin::BuiltinActions::new(
        AppSettings::manager(&settings.cwd, &settings.agent_dir, settings.trusted)
            .settings()
            .clone(),
    ));
    let (builtin_tools, builtin_warnings) = crate::extensions::builtin::builtin_tool_definitions(
        Arc::clone(&builtin_actions) as Arc<dyn crate::core::extensions::types::ExtensionActions>,
        &crate::core::agent_session::extensions::ExtensionRuntime::registered_tools(&*extensions),
        Some(&tool_context_factory),
        Some(&model_registry),
    );
    tools.extend(builtin_tools);
    for warning in &builtin_warnings {
        eprintln!("{}: {}", warning.path, warning.warning);
    }
    // The system prompt's `<tools>` block lists each tool's one-line `promptSnippet`, not its
    // declaration description: the description is written for the provider's tool schema and can be a
    // paragraph, while the snippet is the prompt-facing sentence the original's tool modules declare.
    let snippets = tools
        .iter()
        .filter_map(|tool| {
            let declaration = tool.tool.declaration();
            tool.prompt_snippet
                .clone()
                .map(|snippet| (declaration.name, snippet))
        })
        .collect();
    // The transport is built once and shared: a summary goes out through the same provider auth,
    // proxy and attribution headers a turn does. See `core::agent_session::compactor`.
    let clock: Arc<dyn crate::core::agent_session::seams::Clock> = Arc::new(HostClock);
    // `ctx.modelRegistry`: the same runtime and transport a turn uses.
    extensions.bind_models(crate::core::extensions::model_access::model_access(
        Arc::clone(&model_registry),
        Arc::clone(&stream),
        tokio::runtime::Handle::current(),
    ));
    // The compiled `llama.cpp` built-in: provider registration plus `/llama`, over the same
    // registry a turn uses, so its catalog sync and auth resolve the session's configuration.
    {
        let registry = Arc::new(crate::core::model_registry::ModelRegistry::new(Arc::clone(
            &services.model_runtime,
        )));
        let builtin = crate::extensions::llama::index::LlamaBuiltin::new(Arc::clone(&registry));
        if let Err(message) = builtin.register() {
            eprintln!("failed to register provider \"llama.cpp\": {message}");
        }
        extensions
            .with_runner_locked_async(|runner| {
                runner.bridge().register_command(
                    "builtin:llama.cpp".to_owned(),
                    "llama".to_owned(),
                    "Manage llama.cpp router models".to_owned(),
                );
                runner.add(Box::new(builtin));
            })
            .await;
    }
    let compactor = Arc::new(crate::core::agent_session::ModelCompactor::new(
        Arc::clone(targets.store()),
        Arc::clone(&settings) as Arc<dyn SettingsStore>,
        Arc::clone(&stream),
        Arc::clone(&clock),
        Arc::new(dpi_ai::retry::TokioSleeper),
    ));
    let compactor_dep: Arc<dyn Compactor> = compactor.clone();
    let summarizer_dep: Arc<dyn BranchSummarizer> = compactor;
    let mut deps = SessionDependencies::new(
        Arc::clone(targets.store()),
        Arc::clone(&settings) as Arc<dyn SettingsStore>,
        models as Arc<dyn ModelCatalog>,
        Arc::clone(&resources) as Arc<dyn ResourceProvider>,
        compactor_dep,
        summarizer_dep,
        Arc::clone(&extensions)
            as Arc<dyn crate::core::agent_session::extensions::ExtensionRuntime>,
        Arc::clone(&clock),
    );
    deps.builtin_tools = Arc::new(tools);
    deps.prompt_builder = Arc::new(HostPrompt::new(
        cwd.to_owned(),
        snippets,
        Arc::clone(&resources),
    ));
    deps.cwd = cwd.to_owned();
    // `/export` writes the same document `dpi --export` does, from the session file (`session_exporter`).
    deps.exporter = crate::core::session_exporter::FileSessionExporter::load()
        .ok()
        .map(|exporter| {
            Arc::new(exporter) as Arc<dyn crate::core::agent_session::seams::SessionExporter>
        });
    deps.extension_mode = crate::extensions::ExtensionMode::Tui;
    // Why this session exists: `startup` for the first one, and `new`/`resume`/`fork` for the one a
    // replacement builds. The original emits `session_start` once per session with that reason.
    deps.session_start_reason = start_reason;
    // Cache warming, built with the same four things `core/sdk.ts` builds it with: the transport, the
    // session's own store (so a refresh's `usage` entry is where `/session` reads it), the setting, and
    // the extension seam that may veto or force a refresh.
    deps.cache_warmer = Some(Arc::new(crate::core::cache_warmer::CacheWarmer::new(
        Arc::new(crate::core::cache_warmer::StreamWarmStreamer::new(
            Arc::clone(&stream),
        )),
        Arc::new(crate::core::cache_warmer::StoreWarmSession::new(
            Arc::clone(targets.store()),
        )),
        {
            let settings = Arc::clone(&settings);
            Arc::new(move || settings.cache_warming_mode())
        },
        {
            let extensions = Arc::clone(&extensions);
            Arc::new(move |event| {
                let extensions = Arc::clone(&extensions);
                Box::pin(async move {
                    Ok(crate::core::agent_session::extensions::ExtensionRuntime::cache_warming_decision(
                        extensions.as_ref(),
                        &event,
                    )
                    .await)
                }) as crate::core::cache_warmer::CacheWarmingDecisionFuture
            })
        },
        Arc::clone(&clock),
        Arc::new(crate::core::cache_warmer::TokioCacheWarmerScheduler),
    )));
    deps.previous_session_file = previous_session_file;
    deps.initial_active_tool_names = Some(resolved.initial_active_tool_names.clone());
    deps.uses_default_tools = resolved.uses_default_tools;
    deps.default_tool_modifiers = resolved.default_tool_modifiers.clone();
    deps.allowed_tool_names = resolved.allowed_tool_names.clone();
    deps.excluded_tool_names = resolved.excluded_tool_names.clone();

    let session = AgentSession::create(
        deps,
        AgentOptions {
            stream_fn: Arc::clone(&stream),
            initial_state: AgentInitialState {
                system_prompt: Some(String::new()),
                model: resolved.model.clone(),
                thinking_level: thinking_level_of(resolved.thinking_level),
                tools: Vec::new(),
                messages: targets.store().projection().messages,
            },
            session_id: Some(targets.store().session_id()),
            ..AgentOptions::default()
        },
    );
    if session.model().is_none() {
        return Err(no_model_message());
    }
    // `dpi` for the built-in tools: from here on `tool_search` reads the live registry.
    builtin_actions.bind(&session.core());
    // The session, attached to the handle the transcript was already bound to.
    session_handle.attach(session.core());
    tool_context.bind(&session.core());
    // `session_start` is dispatched by `run_with` once the loop can answer a handler's dialog: the
    // original fires it with the interface already mounted, and awaiting it here would deadlock a
    // handler that asks the user something.
    // The MCP extension: `session_start` connects every configured server and registers its tools on
    // the session. Last, so the session has finished applying its own loadout and a server's tools are
    // not pruned by it; awaited for `direct` servers, whose tools must exist before the first request.
    //
    // The host runs on its own runtime. The interactive mode drives the UI on a current-thread runtime
    // whose frame loop blocks in `std::thread::sleep`, so a connection task spawned there would never be
    // polled again after the first frame - every server stayed `starting` and its tools never registered.
    let mcp_core = session.core();
    let mcp_cwd = cwd.to_owned();
    let mcp_agent_dir = agent_dir.to_owned();
    let mcp_trusted = args.project_trust_override.unwrap_or(true);
    let mcp = mcp_runtime()
        .spawn(async move {
            crate::extensions::mcp::binding::start_mcp(
                mcp_core,
                &mcp_cwd,
                &mcp_agent_dir,
                mcp_trusted,
            )
            .await
        })
        .await
        .map_err(|error| format!("the MCP runtime failed: {error}"))?;
    // The MCP extension joins the runner, which is what makes `/mcp` resolve on the bridge's command
    // table and puts `session_shutdown`, `turn_start` and `tool_call` on its dispatch. Without it the
    // servers connected but nothing listened: `/mcp` was an unknown command and its events never ran.
    // `--no-mcp` and `--no-extensions` skip it, the original's `noExtensions` filter.
    if !args.no_mcp.unwrap_or(false) && !args.no_extensions.unwrap_or(false) {
        crate::extensions::mcp::binding::attach_mcp_extension(&extensions, mcp).await;
    }
    Ok(SessionAssembly {
        session,
        services,
        settings,
        resources,
        extensions,
        stream,
        model_fallback_message: resolved.model_fallback_message,
    })
}

/// The collaborators a session replacement needs: the store factory, the teardown, and the rebuild.
///
/// `create_runtime` reuses [`assemble`], so `/new`, `/fork`, `/resume` and `/import` produce a session with
/// the same prompt, tools and transport as the first one, bound to the target's cwd and store. The
/// diagnostics are taken from the rebuilt services, which is where they are collected.
fn runtime_dependencies(
    args: &Args,
    slot: Arc<SessionSlot>,
    agent_dir: &str,
) -> Arc<RuntimeDependencies> {
    let sessions: Arc<dyn SessionFactory> = Arc::new(InteractiveSessionFactory {
        agent_dir: agent_dir.to_owned(),
        slot,
    });
    let args = args.clone();
    let create_runtime = Arc::new(
        move |target: RuntimeTarget| -> crate::core::agent_session_runtime::futures_like::CreateRuntimeFuture {
            let args = args.clone();
            // The assembly is not `Send`: resources and the package manager hold `Rc`s. The runtime's
            // factory future must be, so the build runs on its own thread with its own current-thread
            // runtime and the finished session is handed back over a channel.
            Box::pin(async move {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let built = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime.block_on(assemble(
                            &args,
                            &target.cwd,
                            &target.agent_dir,
                            target.session_manager,
                            match target.reason {
                                crate::core::agent_session_runtime::StartReason::New => {
                                    crate::extensions::SessionStartReason::New
                                }
                                crate::core::agent_session_runtime::StartReason::Resume => {
                                    crate::extensions::SessionStartReason::Resume
                                }
                                crate::core::agent_session_runtime::StartReason::Fork => {
                                    crate::extensions::SessionStartReason::Fork
                                }
                            },
                            target.previous_session_file.clone(),
                        )),
                        Err(error) => Err(error.to_string()),
                    };
                    let _ = sender.send(built);
                });
                let assembly = receiver
                    .await
                    .map_err(|_| "the session factory stopped before building a session".to_owned())??;
                let diagnostics = assembly.services.diagnostics.clone();
                Ok(CreateAgentSessionRuntimeResult {
                    result: crate::core::sdk::CreateAgentSessionResult {
                        session: assembly.session,
                        extensions: LoadExtensionsResult::default(),
                        model_fallback_message: assembly.model_fallback_message,
                    },
                    services: assembly.services,
                    diagnostics,
                })
            })
        },
    );
    Arc::new(RuntimeDependencies {
        sessions,
        teardown: Arc::new(ScriptedTeardown),
        create_runtime,
    })
}

/// How the CLI's tool flags map onto the SDK option.
fn suppression(args: &Args) -> Option<NoTools> {
    if args.no_tools == Some(true) {
        Some(NoTools::All)
    } else if args.no_builtin_tools == Some(true) {
        Some(NoTools::Builtin)
    } else {
        None
    }
}

/// The message shown when no usable model was found; it names the three ways to provide one.
fn no_model_message() -> String {
    "No model available. Set a provider API key (for example OPENAI_API_KEY or ANTHROPIC_API_KEY), \
     add models.json, or pass --model provider/id."
        .to_owned()
}

/// The providers this build can send to: the generated catalog plus `models.json` providers.
///
/// The built-ins are `dpi-ai`'s `providers_all` table, all 43 with their own auth, endpoints and model
/// lists; the rest are the providers `models.json` declares beyond the catalog, composed from the file
/// with a stream implementation chosen by their models' api. A `models.json` entry for a built-in id is
/// not constructed here: the runtime's composer wraps the built-in, which keeps its auth while taking
/// the file's overrides. An id that is neither built-in nor declared has no models and is dropped,
/// which is what the original's runtime does with an unknown provider.
async fn builtin_providers(agent_dir: &str) -> Vec<Arc<Provider>> {
    // The original's models.json wraps providers in a top-level `providers` object.
    let config = std::fs::read_to_string(format!("{agent_dir}/models.json"))
        .ok()
        .and_then(|text| JsonValue::parse(&text).ok())
        .and_then(|value| match value {
            JsonValue::Object(object) => match object.get("providers") {
                Some(JsonValue::Object(providers)) => Some(providers.clone()),
                _ => Some(object),
            },
            _ => None,
        });
    let http: Arc<dyn dpi_ai::http::HttpClient> = Arc::new(dpi_ai::http::ReqwestClient::new());
    let transport = dpi_ai::providers_all::BuiltinTransport::new(Arc::clone(&http));
    let mut out = dpi_ai::providers_all::builtin_providers(&transport);

    let parts = Arc::new(dpi_ai::provider_bridges::RequestParts {
        http: Arc::clone(&http),
        clock: dpi_ai::clock::Clock::host(),
        hooks: dpi_ai_core::RequestHooks::default(),
        runtime: None,
    });
    let adapter = Arc::new(dpi_ai::openai_completions_provider::AdapterContext {
        http,
        clock: dpi_ai::clock::Clock::host(),
        hooks: dpi_ai_core::RequestHooks::default(),
        runtime: None,
    });
    let declared: Vec<String> = config
        .as_ref()
        .map(|config| config.keys().map(str::to_owned).collect())
        .unwrap_or_default();
    for id in declared {
        if dpi_ai::providers_all::provider_spec(&id).is_some() {
            continue;
        }
        let models = models_for(&id, config.as_ref());
        let Some(api) = models.first().map(|model| model.api.as_str().to_owned()) else {
            continue;
        };
        let Some(streams) = streams_for_api(&api, &parts, &adapter) else {
            continue;
        };
        let auth = ProviderAuth {
            api_key: Some(Arc::new(EnvApiKeyAuth::new(
                id.clone(),
                dpi_ai::providers_all::provider_spec(&id)
                    .map(|spec| {
                        spec.env_vars
                            .iter()
                            .map(|name| (*name).to_owned())
                            .collect::<Vec<String>>()
                    })
                    .unwrap_or_default(),
            ))),
            oauth: None,
        };
        if let Ok(provider) = Provider::create(CreateProviderOptions {
            id: id.clone(),
            name: None,
            models: models.into_iter().map(AnyModel::Chat).collect(),
            auth,
            api: ApiImplementations::Single(streams),
            classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
        }) {
            out.push(Arc::new(provider));
        }
    }
    out
}

/// The models of one provider: `models.json` when it declares them, otherwise the built-in catalog.
///
/// A `models.json` entry that only overrides an endpoint or a key leaves the model list to the
/// catalog, which is the original's rule: the file's `models` replaces it, anything else composes on
/// top of the provider the catalog builds.
fn models_for(id: &str, config: Option<&dpi_ai_core::JsonObject>) -> Vec<Model> {
    if let Some(entry) = config.and_then(|config| config.get(id))
        && entry
            .get("models")
            .and_then(JsonValue::as_array)
            .is_some_and(|models| !models.is_empty())
    {
        return match crate::core::provider_composer::apply_models_json(id, &[], Some(entry)) {
            Ok(models) => models
                .into_iter()
                .filter_map(|model| match model {
                    AnyModel::Chat(model) => Some(model),
                    _ => None,
                })
                .collect(),
            Err(error) => {
                eprintln!("{error}");
                Vec::new()
            }
        };
    }
    dpi_ai::providers_all::get_builtin_models(id)
}

/// The model `--provider`/`--model` names, resolved the way `resolveCliModel` does.
///
/// The reference is looked up in the composed catalogue rather than the built-in provider list, so a
/// provider `models.json` declares or an extension registers at load is reachable - the flags are
/// the user's explicit choice and silently dropping them is the bug this exists to avoid. A
/// reference that matches nothing is an error diagnostic, not a fallback: the original reports
/// `Model "<ref>" not found` rather than starting on some other model.
///
/// The answer is the model and the thinking level a `:level` suffix asked for, which applies only
/// when `--thinking` did not name one.
fn resolve_requested_model(
    args: &Args,
    runtime: &crate::core::model_runtime::ModelRuntime,
    diagnostics: &mut Vec<crate::core::agent_session_services::AgentSessionRuntimeDiagnostic>,
) -> Option<(Model, Option<dpi_ai_core::model::ModelThinkingLevel>)> {
    use crate::core::agent_session_services::DiagnosticLevel;
    if args.provider.is_some() && args.model.is_none() {
        diagnostics.push(DiagnosticLevel::Error.diagnostic(format!(
            "--provider requires --model (for example: --provider {} --model <pattern>)",
            args.provider.clone().unwrap_or_default()
        )));
        return None;
    }
    let pattern = args
        .model
        .as_deref()
        .filter(|pattern| !pattern.is_empty())?;
    let models = runtime.get_models(None);
    if models.is_empty() {
        diagnostics.push(DiagnosticLevel::Error.diagnostic(
            "No models available. Check your installation or add models to models.json.",
        ));
        return None;
    }
    let resolved = crate::core::model_resolver::resolve_cli_model(
        &crate::core::model_resolver::ResolveCliModelOptions {
            cli_provider: args.provider.as_deref(),
            cli_model: Some(pattern),
            cli_thinking: args.thinking,
            inline_api_key: args.api_key.is_some(),
            models: &models,
            has_configured_auth: &|provider: &str| runtime.has_configured_auth(provider),
        },
    );
    if let Some(warning) = &resolved.warning {
        diagnostics.push(DiagnosticLevel::Warning.diagnostic(warning.clone()));
    }
    if let Some(error) = &resolved.error {
        diagnostics.push(DiagnosticLevel::Error.diagnostic(error.clone()));
    }
    resolved.model.map(|model| (model, resolved.thinking_level))
}

/// The stream functions of one api, from the one resolver every host shares.
///
/// This used to be a second copy that knew six wire spellings, which is how the interactive probe
/// drifted from the extension path and lost `azure-openai-responses` and the three adapters added
/// later. Delegating means a wire is served everywhere the moment it is served once.
fn streams_for_api(
    api: &str,
    _parts: &Arc<dpi_ai::provider_bridges::RequestParts>,
    _adapter: &Arc<dpi_ai::openai_completions_provider::AdapterContext>,
) -> Option<Arc<ProviderStreams>> {
    crate::core::extensions::model_access::streams_for_api(api)
}

/// A `dpi-agent` transport over the ported facade: transcript in, provider stream out.
fn provider_stream(
    runtime: Arc<ModelRuntime>,
    credentials: Arc<dyn CredentialStore>,
) -> Arc<dyn StreamFn> {
    let deps = FacadeDeps {
        provider: Arc::new(move |id: &str| {
            runtime.get_provider(id).map(|provider| {
                Arc::new(FacadeProvider {
                    id: provider.id.clone(),
                    auth: provider.auth.clone(),
                    dispatch: Arc::clone(&provider)
                        as Arc<dyn dpi_ai::models_facade::ProviderDispatch>,
                })
            })
        }),
        credentials,
        auth_context: Arc::new(ProcessAuthContext),
        identity: None,
    };
    dpi_agent::stream_fn(move |model, transcript, options| {
        // `stream_fn` takes an `Fn`, so every captured value is cloned into the returned future;
        // nothing borrows the caller's model past this call.
        let deps = deps.clone();
        let model = model.clone();
        let context = Context {
            messages: transcript.messages.clone(),
            ..Context::default()
        };
        let provider_options =
            serde_json::to_string(&options)
                .ok()
                .and_then(|text| match JsonValue::parse(&text) {
                    Ok(JsonValue::Object(object)) => Some(object),
                    _ => None,
                });
        let caller = CallerOptions {
            api_key: options.api_key.clone(),
            env: options.env.clone(),
            headers: options.headers.clone(),
            identity: options.identity.clone(),
            session_id: options.session_id.clone(),
            provider_options,
            ..CallerOptions::default()
        };
        async move {
            // The agent loop streams through the provider's *simple* member, which is what the original's
            // `streamSimple` does: it computes the output ceiling and the sampling defaults from the
            // model. Dispatching the full member here would drop `max_completion_tokens`, which a turn
            // carries.
            stream_simple(&model, &context, caller, &deps)
        }
    })
}

/// Start the interactive renderer over a real terminal.
pub fn run(session: AgentSession, initial: String) -> Result<(), String> {
    run_with(
        session,
        Box::new(ProcessTerminal::new()),
        initial,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

/// The component a command's `section` call becomes: a blank line, an optional border, the title, and the
/// markdown body. The blank line is the original's `Spacer(1)` before every block it adds to the chat.
fn section_component(title: &str, body: &str, frame: Frame) -> SharedComponent {
    let theme = current_theme();
    let mut children: Vec<SharedComponent> =
        vec![Rc::new(RefCell::new(dpi_tui::components::basic::Spacer::new(1))) as SharedComponent];
    if frame == Frame::Bordered {
        children.push(Rc::new(RefCell::new(
            crate::modes::interactive::components::leaves::DynamicBorder::from_active_theme(),
        )) as SharedComponent);
    }
    children.push(Rc::new(RefCell::new(dpi_tui::components::basic::Text::new(
        theme.bold(&theme.fg("accent", title)),
        1,
        0,
        None,
    ))) as SharedComponent);
    children.push(
        Rc::new(RefCell::new(dpi_tui::components::markdown::Markdown::new(
            body,
            1,
            1,
            crate::modes::interactive::theme::theme::markdown_theme_arc(Arc::clone(&theme)),
            None,
            dpi_tui::components::markdown::MarkdownOptions::default(),
        ))) as SharedComponent,
    );
    if frame == Frame::Bordered {
        children.push(Rc::new(RefCell::new(
            crate::modes::interactive::components::leaves::DynamicBorder::from_active_theme(),
        )) as SharedComponent);
    }
    Rc::new(RefCell::new(dpi_tui::components::basic::VStack::new(
        children, 0,
    ))) as SharedComponent
}

/// `getChangelogForDisplay` and its `lastChangelogVersion` write.
///
/// A resumed session shows nothing and leaves the setting alone; a fresh install records the current
/// version without showing anything; entries newer than the stored version are shown once and the
/// setting is advanced. That is the original's three-branch function, with the reading and writing
/// kept here so the decision itself stays testable.
fn startup_changelog(
    settings: &AppSettings,
    resumed: bool,
    theme: &Arc<Theme>,
) -> Vec<SharedComponent> {
    use crate::utils::changelog::{changelog_path, parse_changelog};
    let entries = changelog_path()
        .map(|path| parse_changelog(&path))
        .unwrap_or_default();
    let stored = settings.last_changelog_version();
    let decision = crate::modes::interactive::startup_notices::changelog_decision(
        &entries,
        stored.as_deref(),
        crate::config::MIRRORED_VERSION,
        resumed,
    );
    if let Some(version) = decision.record.as_deref() {
        settings.set_last_changelog_version(version);
    }
    decision
        .markdown
        .as_deref()
        .map_or_else(Vec::new, |markdown| {
            crate::modes::interactive::startup_notices::changelog_components(markdown, theme)
        })
}

/// Mounts a selector the command layer asked for.
///
/// The command says *which* selector; the host wires the answer, because each one needs a callback into
/// the state it belongs to. The model, thinking and tree menus are mounted by the loop itself, from the
/// flags their keybindings share, and are routed back to those flags before this is called.
/// The banner text a completed catalog refresh leaves on the `/scoped-models` menu.
///
/// The three shapes are the original's (`interactive-mode.ts:5732-5742`): a timeout, per-provider
/// failures, and success. `RefreshResult` cannot tell a timeout apart from another abort, which the
/// original reports as a timeout because its own timer is what aborts, so an aborted refresh says
/// "timed out" here too.
fn scoped_refresh_status(
    result: &crate::core::model_runtime::RefreshResult,
) -> (String, RefreshStatusKind) {
    if result.aborted {
        return (
            "Model refresh timed out; showing cached models.".to_owned(),
            RefreshStatusKind::Warning,
        );
    }
    if !result.errors.is_empty() {
        let names = result.errors.keys().cloned().collect::<Vec<_>>().join(", ");
        return (
            format!("Could not refresh {names}; showing cached models."),
            RefreshStatusKind::Warning,
        );
    }
    (
        "Model catalogs refreshed.".to_owned(),
        RefreshStatusKind::Success,
    )
}

fn open_selector(
    state: &Rc<RefCell<State>>,
    selector: Selector,
    tui: &Rc<Renderer>,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
    session_slot: Option<&Arc<SessionSlot>>,
    model_runtime: Option<&Arc<ModelRuntime>>,
    agent_dir: &str,
) {
    let session = state.borrow().completion_session.clone();
    let component: Option<SharedComponent> = match selector {
        Selector::Mcp => {
            // The manager reads the live host on every render, so each action only has to ask the
            // session thread to run it; the answer repaints this view through `Update::Refresh`.
            let weak = Rc::downgrade(state);
            let close = weak.clone();
            let action_commands = commands.clone();
            Some(Rc::new(RefCell::new(McpManagerComponent::new(
                Rc::new(move || {
                    if let Some(state) = close.upgrade() {
                        state.borrow_mut().close_selector();
                    }
                }),
                Rc::new(move |server, action| {
                    let _ = action_commands.send(Command::McpAction {
                        server: server.to_owned(),
                        action: action.to_owned(),
                    });
                }),
            ))) as SharedComponent)
        }
        Selector::Trust => {
            let cwd = session.store().cwd();
            let agent_dir = agent_dir.to_owned();
            let store =
                crate::trust_manager::ProjectTrustStore::new(std::path::Path::new(&agent_dir));
            let saved = store.get_entry(std::path::Path::new(&cwd)).ok().flatten();
            let trusted = session.settings().is_project_trusted();
            let state_for_select = Rc::clone(state);
            let state_for_cancel = Rc::clone(state);
            let sink = SinkSender(state.borrow().updates.clone());
            let agent_dir_for_select = agent_dir.clone();
            Some(Rc::new(RefCell::new(TrustSelectorComponent::new(
                &cwd,
                saved,
                trusted,
                Box::new(move |selection: crate::modes::interactive::components::trust_selector::TrustSelection| {
                    let store =
                        crate::trust_manager::ProjectTrustStore::new(std::path::Path::new(&agent_dir_for_select));
                    let saved = store.set_many(&selection.updates);
                    match saved {
                        Ok(()) => sink.status(&slash::trust::saved(selection.trusted, crate::config::DEFAULT_APP_NAME)),
                        Err(error) => sink.error(&error.to_string()),
                    }
                    state_for_select.borrow_mut().close_selector();
                }),
                Box::new(move || state_for_cancel.borrow_mut().close_selector()),
            ))) as SharedComponent)
        }
        Selector::Fork => {
            let messages: Vec<
                crate::modes::interactive::components::user_message_selector::UserMessageItem,
            > = session
                .user_messages_for_forking()
                .into_iter()
                .map(|point| {
                    crate::modes::interactive::components::user_message_selector::UserMessageItem {
                        id: point.entry_id,
                        text: point.text,
                        timestamp: None,
                    }
                })
                .collect();
            let initial = messages.last().map(|message| message.id.clone());
            let commands = commands.clone();
            let state_for_select = Rc::clone(state);
            let state_for_cancel = Rc::clone(state);
            Some(Rc::new(RefCell::new(
                crate::modes::interactive::components::user_message_selector::UserMessageSelectorComponent::new(
                    messages,
                    Box::new(move |entry_id: &str| {
                        let _ = commands.send(Command::ForkEntry(entry_id.to_owned()));
                        state_for_select.borrow_mut().close_selector();
                    }),
                    Box::new(move || state_for_cancel.borrow_mut().close_selector()),
                    initial.as_deref(),
                ),
            )) as SharedComponent)
        }
        Selector::Session => {
            let cwd = session.store().cwd();
            let session_dir = session_slot
                .and_then(|slot| slot.manager())
                .map(|manager| manager.session_dir());
            let lists = session_menu::lists(&cwd, session_dir.as_deref(), agent_dir);
            let current_file = session.store().session_file();
            let weak = Rc::downgrade(state);
            let switch_commands = commands.clone();
            let select_weak = weak.clone();
            let host = session_menu::SessionMenuHost {
                on_select: Rc::new(move |path| {
                    let _ = switch_commands.send(Command::SwitchSession(path.to_owned()));
                    close_mounted(&select_weak);
                }),
                on_cancel: {
                    let weak = weak.clone();
                    Rc::new(move || close_mounted(&weak))
                },
                on_exit: {
                    let weak = weak.clone();
                    Rc::new(move || {
                        if let Some(state) = weak.upgrade() {
                            state.borrow_mut().exit_requested = true;
                        }
                    })
                },
            };
            Some(Rc::new(RefCell::new(session_menu::selector(
                lists,
                current_file.as_deref(),
                crate::utils::paths::host_path_platform(),
                host,
            ))) as SharedComponent)
        }
        Selector::Settings => {
            let store = menu_settings(&session, agent_dir);
            let weak = Rc::downgrade(state);
            let sink = SinkSender(state.borrow().updates.clone());
            let reload_session = session.clone();
            let changed_weak = weak.clone();
            let changed_agent_dir = agent_dir.to_owned();
            let host = SettingsMenuHost {
                status: Rc::new(move |message| sink.status(message)),
                changed: Rc::new(move || {
                    // The session's settings view is a snapshot of the documents this menu writes, so it
                    // has to re-read them: the original's callbacks and its session share one
                    // `settingsManager` object, and this is the port's equivalent of that.
                    let _ = reload_session.settings().reload();
                    // `applyRuntimeSettings`: the fullscreen renderer keeps the copy-on-select, wheel
                    // and scrollbar settings in its own state, so a change has to reach it too.
                    if let Some(state) = changed_weak.upgrade() {
                        let store = menu_settings(&reload_session, &changed_agent_dir);
                        state.borrow().apply_fullscreen_settings(store.as_ref());
                    }
                    mark_dirty(&changed_weak);
                }),
                close: Rc::new(move || close_mounted(&weak)),
            };
            // The row reports the renderer's real mode, not the setting: the original shows
            // `this.ui.mode` so a value that could not be applied is not claimed as applied.
            let config = settings_menu::config(store.as_ref(), &session, settings_mode(tui.mode()));
            Some(Rc::new(RefCell::new(SettingsSelectorComponent::new(
                config,
                settings_menu::callbacks(store, session.clone(), host),
            ))) as SharedComponent)
        }
        Selector::ScopedModels => {
            let store = menu_settings(&session, agent_dir);
            let configured = session.settings().enabled_models();
            let config = scoped_models_menu::config(&session, configured);
            let models = config.all_models.clone();
            let sink = SinkSender(state.borrow().updates.clone());
            let change_commands = commands.clone();
            let weak = Rc::downgrade(state);
            let persist_store = Rc::clone(&store);
            let persist_sink = sink;
            let host = scoped_models_menu::ScopedModelsHost {
                on_change: Rc::new(move |enabled| {
                    let _ = change_commands.send(Command::SetScopedModels(enabled));
                }),
                on_persist: Rc::new(move |patterns| {
                    match scoped_models_menu::persist(persist_store.as_ref(), patterns) {
                        Ok(()) => persist_sink.status("Model selection saved to settings"),
                        Err(error) => {
                            persist_sink.error(&format!("Failed to save setting: {error}"))
                        }
                    }
                }),
                close: Rc::new(move || close_mounted(&weak)),
            };
            let component = Rc::new(RefCell::new(ScopedModelsSelectorComponent::new(
                config,
                scoped_models_menu::callbacks(models, host),
            )));
            // `refreshModelCatalogs` on mount: the original starts it here and updates the banner
            // when it settles, which is why an offline run shows "refreshed" and not "refreshing".
            if let Some(runtime) = model_runtime {
                let generation = {
                    let mut state = state.borrow_mut();
                    state.scoped_selector = Some(Rc::clone(&component));
                    state.scoped_generation += 1;
                    state.scoped_generation
                };
                let _ = commands.send(Command::RefreshModels(Arc::clone(runtime), generation));
            }
            Some(component as SharedComponent)
        }
        Selector::Logout => {
            let _ = commands.send(Command::ListCredentials);
            return;
        }
        Selector::Login { provider } => {
            let (step, context) = login_first_step(model_runtime, provider.as_deref());
            mount_login_step(state, step, context, commands);
            return;
        }
        Selector::Model { .. } | Selector::Thinking | Selector::Tree => None,
    };
    if let Some(component) = component {
        state.borrow_mut().selector = Some(Rc::clone(&component));
        state.borrow().redraw();
        tui.set_focus(Some(component));
    }
}

/// A settings store over the two documents the menus write, loaded when a menu opens.
///
/// The manager is created per mount rather than shared with `AppSettings`: the menu needs the whole
/// typed surface, and a `SettingsManager` over the same files is the same document. Every write flushes,
/// and the session's own view re-reads it through the callbacks.
fn menu_settings(session: &AgentSession, agent_dir: &str) -> Rc<dyn SettingsMenuSettings> {
    let cwd = session.store().cwd();
    Rc::new(LiveSettings::new(
        Box::new(FileSettingsStorage::new(
            Path::new(&cwd),
            Path::new(agent_dir),
            crate::config::DEFAULT_CONFIG_DIR_NAME,
            Box::new(DirectorySettingsLock),
        )),
        session.settings().is_project_trusted(),
    ))
}

/// Asks the loop for a repaint without touching the TUI from inside a selector callback.
fn mark_dirty(state: &std::rc::Weak<RefCell<State>>) {
    if let Some(state) = state.upgrade() {
        state.borrow_mut().needs_redraw = true;
    }
}

/// Unmounts the selector and restores the editor.
fn close_mounted(state: &std::rc::Weak<RefCell<State>>) {
    if let Some(state) = state.upgrade() {
        state.borrow_mut().close_selector();
    }
}

/// The menus a login step may return to, and whether the picker came from the auth-type menu.
///
/// The original reopens the auth-type menu when a provider picker is cancelled but only if it was
/// reached from one; a picker opened for `/login <ref>` closes instead.
#[derive(Clone)]
struct LoginContext {
    all: Vec<LoginOption>,
    scoped: Option<Vec<LoginOption>>,
    from_auth_type: bool,
}

/// The first step `/login` shows, `handleLoginCommand`.
fn login_first_step(
    model_runtime: Option<&Arc<ModelRuntime>>,
    provider_ref: Option<&str>,
) -> (LoginStep, LoginContext) {
    let all = model_runtime.map_or_else(Vec::new, |runtime| {
        auth_menu::login_options(&runtime.get_providers(), runtime.as_ref(), None)
    });
    let context = LoginContext {
        all: all.clone(),
        scoped: None,
        from_auth_type: false,
    };
    let Some(provider_ref) = provider_ref else {
        return (auth_menu::auth_type_step(&all, None), context);
    };
    let rows = auth_menu::rows(&all);
    let matches = crate::provider_matching::find_matching_providers(&rows, provider_ref);
    if matches.len() == 1
        && let Some(option) = all.iter().find(|option| {
            option.row.id == matches[0].id && option.row.auth_type == matches[0].auth_type
        })
    {
        return (LoginStep::Direct(option.clone()), context);
    }
    if matches.len() > 1 {
        let ids: std::collections::BTreeSet<&str> =
            matches.iter().map(|row| row.id.as_str()).collect();
        if ids.len() == 1 {
            let scoped: Vec<LoginOption> = all
                .iter()
                .filter(|option| ids.contains(option.row.id.as_str()))
                .cloned()
                .collect();
            let step = auth_menu::auth_type_step(&all, Some(&scoped));
            return (
                step,
                LoginContext {
                    all,
                    scoped: Some(scoped),
                    from_auth_type: false,
                },
            );
        }
    }
    (
        auth_menu::provider_step(None, &all, Some(provider_ref.to_owned())),
        context,
    )
}

/// Mounts one login step. The selectors' callbacks only record the next step; this loop mounts it.
fn mount_login_step(
    state: &Rc<RefCell<State>>,
    step: LoginStep,
    context: LoginContext,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
) {
    match step {
        LoginStep::Status(message) => {
            state.borrow_mut().status = Some(message);
            state.borrow().redraw();
        }
        LoginStep::AuthType { title, choices } => {
            let labels: Vec<String> = choices.iter().map(|choice| choice.label.clone()).collect();
            let weak = Rc::downgrade(state);
            let pending = Rc::clone(state);
            let selection = choices;
            let select_context = context.clone();
            let cancel_weak = weak.clone();
            let selector = ExtensionSelectorComponent::new(
                &title,
                labels,
                Box::new(move |label| {
                    let Some(choice) = selection.iter().find(|choice| choice.label == label) else {
                        return;
                    };
                    let step = auth_menu::after_auth_type_choice(
                        choice,
                        &select_context.all,
                        select_context.scoped.as_deref(),
                    );
                    // The loop mounts it: a callback runs inside the TUI's own input dispatch.
                    pending.borrow_mut().pending_login = Some((
                        step,
                        LoginContext {
                            all: select_context.all.clone(),
                            scoped: select_context.scoped.clone(),
                            from_auth_type: true,
                        },
                    ));
                }),
                Box::new(move || {
                    if let Some(state) = cancel_weak.upgrade() {
                        state.borrow_mut().pending_close = true;
                    }
                }),
                ExtensionSelectorOptions::default(),
            );
            mount_component(state, Rc::new(RefCell::new(selector)) as SharedComponent);
        }
        LoginStep::Providers { providers, search } => {
            let pending = Rc::clone(state);
            let select_context = context.clone();
            let cancel_weak = Rc::downgrade(state);
            let cancel_context = context.clone();
            let selector = OAuthSelectorComponent::new(
                AuthSelectorMode::Login,
                providers,
                Box::new(move |provider_id, auth_type| {
                    let option = select_context.all.iter().find(|option| {
                        option.row.id == provider_id && option.row.auth_type == auth_type
                    });
                    if let Some(option) = option {
                        pending.borrow_mut().pending_login = Some((
                            LoginStep::Direct(option.clone()),
                            LoginContext {
                                all: select_context.all.clone(),
                                scoped: select_context.scoped.clone(),
                                from_auth_type: true,
                            },
                        ));
                    }
                }),
                Box::new(move || {
                    if let Some(state) = cancel_weak.upgrade() {
                        let mut state = state.borrow_mut();
                        if cancel_context.from_auth_type {
                            state.pending_login = Some((
                                auth_menu::auth_type_step(
                                    &cancel_context.all,
                                    cancel_context.scoped.as_deref(),
                                ),
                                LoginContext {
                                    from_auth_type: false,
                                    ..cancel_context.clone()
                                },
                            ));
                        } else {
                            state.pending_close = true;
                        }
                    }
                }),
                search.as_deref(),
            );
            mount_component(state, Rc::new(RefCell::new(selector)) as SharedComponent);
        }
        LoginStep::Direct(option) => start_login(state, &option.row, commands),
    }
}

/// Puts a component where the editor is, the way `showSelector` does.
fn mount_component(state: &Rc<RefCell<State>>, component: SharedComponent) {
    {
        let mut state = state.borrow_mut();
        state.selector = Some(Rc::clone(&component));
        state.redraw();
        state.tui.set_focus(Some(Rc::clone(&component)));
    }
}

/// Reads the extensions' `ctx.ui` table and applies what changed.
///
/// A widget or a status line is set from the extension's own thread while this loop runs, so there
/// is nothing to subscribe to: the table is read each iteration and compared with the last one. The
/// comparison is the difference between a poll and a repaint, which is why a no-op read costs one
/// mutex acquisition and no frame.
fn sync_extension_ui(state: &Rc<RefCell<State>>, now_ms: u64) -> bool {
    let Some(extensions) = state.borrow().extensions.clone() else {
        return false;
    };
    let table = extensions.ui_state();
    let mut state = state.borrow_mut();
    let previous_statuses = state.extension_ui.statuses.clone();
    let previous_title = state.extension_ui.title.clone();
    let previous_thinking_label = state.extension_ui.hidden_thinking_label.clone();
    let mut applied = state.extension_applied.clone();
    let mut one_shot = OneShot::default();
    let changed = state.extension_ui.sync(&table, &mut applied, &mut one_shot);
    state.extension_applied = applied;

    // The editor setters are commands, not state: apply them even when the projection is unchanged.
    if let Some(text) = one_shot.editor_text.take() {
        state.editor.borrow_mut().editor_mut().set_text(&text);
    }
    if let Some(text) = one_shot.editor_paste.take() {
        // `pasteToEditor` forwards the paste sequence to the editor's own input, which is what the
        // original does; the editor's paste handling normalises newlines and grows the buffer.
        state
            .editor
            .borrow_mut()
            .handle_input(&format!("\u{1b}[200~{text}\u{1b}[201~"));
    }

    let mut repaint = changed;
    // `setStatus`: the footer draws every status, sorted, on one line of its own.
    if previous_statuses != state.extension_ui.statuses {
        for (key, text) in &state.extension_ui.statuses {
            state.footer_data.set_extension_status(key, Some(text));
        }
        for (key, _) in &previous_statuses {
            if !state
                .extension_ui
                .statuses
                .iter()
                .any(|(candidate, _)| candidate == key)
            {
                state.footer_data.set_extension_status(key, None);
            }
        }
        state.footer.borrow_mut().invalidate();
        state.footer.borrow_mut().refresh();
        repaint = true;
    }
    // `setTitle`: the terminal's own title, which the original sets through its UI handle.
    if previous_title != state.extension_ui.title {
        apply_terminal_title(state.extension_ui.title.as_deref());
    }
    // `setHiddenThinkingLabel`: assistant rows are rebuilt per frame, so the label is handed to the
    // transcript rather than pushed into the mounted component.
    if previous_thinking_label != state.extension_ui.hidden_thinking_label {
        let label = state.extension_ui.hidden_thinking_label.clone();
        state.viewport.set_hidden_thinking_label(label);
        repaint = true;
    }
    repaint |= sync_working_indicator(&mut state, now_ms);
    if repaint {
        state.redraw();
    }
    repaint
}

/// Writes the terminal's title, the escape `setTitle` becomes.
fn apply_terminal_title(title: Option<&str>) {
    use std::io::{IsTerminal, Write};
    let Some(title) = title.filter(|title| !title.is_empty()) else {
        return;
    };
    let mut stdout = std::io::stdout();
    if !stdout.is_terminal() {
        return;
    }
    let _ = write!(stdout, "\u{1b}]0;{title}\u{7}");
    let _ = stdout.flush();
}

/// Mounts or removes the loader row a running turn shows, honouring the extension's settings.
fn sync_working_indicator(state: &mut State, now_ms: u64) -> bool {
    // The compaction spinner owns the editor's indicator slot while it is mounted; it animates
    // through its own render handle, so there is nothing to advance here.
    if state.compaction_indicator.is_some() {
        return false;
    }
    // The retry countdown owns the editor's indicator slot while it is mounted, and advances one
    // second at a time rather than following the spinner's interval.
    if let Some(indicator) = state.retry_indicator.clone() {
        if now_ms >= state.retry_tick_ms.saturating_add(1000) {
            state.retry_tick_ms = now_ms;
            indicator.borrow_mut().tick_second();
        }
        return false;
    }
    let wanted = state.viewport.is_streaming() && state.extension_ui.working_visible;
    if !wanted {
        if state.working_indicator.take().is_some() {
            state.editor.borrow_mut().set_working_status_indicator(None);
            state.working_options = None;
            return true;
        }
        return false;
    }
    let message = state
        .extension_ui
        .working_message
        .clone()
        .unwrap_or_else(|| "Working".to_owned());
    let options = state.extension_ui.working_indicator.clone();
    if let Some(indicator) = &state.working_indicator {
        // The loader asks the renderer for its own frames through the handle it was built with, so
        // advancing it is not a change this function reports: only mounting and unmounting are.
        indicator.borrow_mut().set_message(message.clone());
        indicator.borrow_mut().tick(now_ms);
        if state.working_options == options {
            return false;
        }
        // `setWorkingIndicator` changes the frames, which are fixed at construction.
        state.editor.borrow_mut().set_working_status_indicator(None);
        state.working_indicator = None;
    }
    let indicator = Rc::new(RefCell::new(WorkingStatusIndicator::build(
        Some(state.tui.render_handle()),
        message,
        options.clone(),
        None,
    )));
    indicator.borrow_mut().start(now_ms);
    state
        .editor
        .borrow_mut()
        .set_working_status_indicator(Some(Rc::clone(&indicator)));
    state.working_indicator = Some(indicator);
    state.working_options = options;
    true
}

/// The answer a cancelled dialog returns, which the prelude maps to `undefined`/`false`.
const DIALOG_CANCELLED: &str = "{\"cancelled\":true}";

/// Sends one answer to the waiting extension, once.
fn answer_dialog(reply: &Rc<RefCell<Option<std::sync::mpsc::Sender<String>>>>, answer: String) {
    if let Some(sender) = reply.borrow_mut().take() {
        let _ = sender.send(answer);
    }
}

/// The `{"value": ...}` answer the prelude reads back.
fn dialog_value(value: dpi_ai_core::JsonValue) -> String {
    serde_json::json!({ "value": value }).to_string()
}

/// Unmounts the dialog and gives the editor its focus back.
fn dismiss_dialog(state: &std::rc::Weak<RefCell<State>>) {
    let Some(state) = state.upgrade() else {
        return;
    };
    let mut state = state.borrow_mut();
    state.selector = None;
    state.redraw();
    // The editor slot, not the built-in editor: a custom `setEditorComponent` owns the keystrokes.
    let editor = Rc::clone(&state.editor_slot);
    state.tui.set_focus(Some(editor));
}

/// Mounts one `ctx.ui` question in the editor's place, in the component the original uses.
fn mount_extension_dialog(state: &Rc<RefCell<State>>, dialog: ExtensionDialog) {
    let ExtensionDialog {
        kind,
        request,
        reply,
    } = dialog;
    let reply = Rc::new(RefCell::new(Some(reply)));
    let weak = Rc::downgrade(state);
    let text = |member: &str| {
        request
            .get(member)
            .and_then(dpi_ai_core::JsonValue::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let timeout_ms = request
        .get("opts")
        .and_then(|opts| opts.get("timeout"))
        .and_then(dpi_ai_core::JsonValue::as_number)
        .map(|timeout| timeout.get())
        .filter(|timeout| *timeout > 0.0)
        .map(|timeout| timeout as u64);
    match kind.as_str() {
        "select" => {
            let title = text("title");
            let options: Vec<String> = request
                .get("options")
                .and_then(dpi_ai_core::JsonValue::as_array)
                .map(|options| {
                    options
                        .iter()
                        .map(|option| match option {
                            dpi_ai_core::JsonValue::String(text) => text.clone(),
                            other => other.as_str().unwrap_or_default().to_owned(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let select_reply = Rc::clone(&reply);
            let select_state = weak.clone();
            let cancel_reply = Rc::clone(&reply);
            let cancel_state = weak.clone();
            let selector = ExtensionSelectorComponent::new(
                &title,
                options,
                Box::new(move |choice: &str| {
                    answer_dialog(
                        &select_reply,
                        dialog_value(dpi_ai_core::JsonValue::String(choice.to_owned())),
                    );
                    dismiss_dialog(&select_state);
                }),
                Box::new(move || {
                    answer_dialog(&cancel_reply, DIALOG_CANCELLED.to_owned());
                    dismiss_dialog(&cancel_state);
                }),
                ExtensionSelectorOptions {
                    timeout_ms,
                    ..ExtensionSelectorOptions::default()
                },
            );
            mount_component(state, Rc::new(RefCell::new(selector)) as SharedComponent);
        }
        "confirm" => {
            // `showExtensionConfirm`: the title and the message become one selector of Yes and No.
            let title = format!("{}\n{}", text("title"), text("message"));
            let confirm_reply = Rc::clone(&reply);
            let confirm_state = weak.clone();
            let cancel_reply = Rc::clone(&reply);
            let cancel_state = weak.clone();
            let selector = ExtensionSelectorComponent::new(
                &title,
                vec!["Yes".to_owned(), "No".to_owned()],
                Box::new(move |choice: &str| {
                    answer_dialog(
                        &confirm_reply,
                        dialog_value(dpi_ai_core::JsonValue::Bool(choice == "Yes")),
                    );
                    dismiss_dialog(&confirm_state);
                }),
                Box::new(move || {
                    answer_dialog(&cancel_reply, DIALOG_CANCELLED.to_owned());
                    dismiss_dialog(&cancel_state);
                }),
                ExtensionSelectorOptions {
                    timeout_ms,
                    ..ExtensionSelectorOptions::default()
                },
            );
            mount_component(state, Rc::new(RefCell::new(selector)) as SharedComponent);
        }
        "input" => {
            let title = text("title");
            let placeholder = text("placeholder");
            let submit_reply = Rc::clone(&reply);
            let submit_state = weak.clone();
            let cancel_reply = Rc::clone(&reply);
            let cancel_state = weak.clone();
            let input = ExtensionInputComponent::new(
                &title,
                Some(placeholder.as_str()),
                Box::new(move |value: String| {
                    answer_dialog(
                        &submit_reply,
                        dialog_value(dpi_ai_core::JsonValue::String(value)),
                    );
                    dismiss_dialog(&submit_state);
                }),
                Box::new(move || {
                    answer_dialog(&cancel_reply, DIALOG_CANCELLED.to_owned());
                    dismiss_dialog(&cancel_state);
                }),
                ExtensionInputOptions {
                    timeout_ms,
                    ..ExtensionInputOptions::default()
                },
            );
            mount_component(state, Rc::new(RefCell::new(input)) as SharedComponent);
        }
        "editor" => {
            let title = text("title");
            let prefill = text("prefill");
            let keybindings = Rc::clone(&state.borrow().keybindings);
            let submit_reply = Rc::clone(&reply);
            let submit_state = weak.clone();
            let cancel_reply = Rc::clone(&reply);
            let cancel_state = weak.clone();
            let editor = ExtensionEditorComponent::new(
                keybindings,
                &title,
                Some(prefill.as_str()),
                Box::new(move |value: String| {
                    answer_dialog(
                        &submit_reply,
                        dialog_value(dpi_ai_core::JsonValue::String(value)),
                    );
                    dismiss_dialog(&submit_state);
                }),
                Box::new(move || {
                    answer_dialog(&cancel_reply, DIALOG_CANCELLED.to_owned());
                    dismiss_dialog(&cancel_state);
                }),
                ExtensionEditorOptions::default(),
                None,
            );
            mount_component(state, Rc::new(RefCell::new(editor)) as SharedComponent);
        }
        // `custom` is a component factory from the extension's JavaScript heap; this build has no
        // entry point that renders one, so the dialog is declined the way a headless run declines it.
        _ => answer_dialog(&reply, DIALOG_CANCELLED.to_owned()),
    }
}

/// `/share` and `/bug` on the UI thread: the flow's overlay takes the editor's place.
///
/// The original's flow contexts carry the `ui`, the editor container and two line callbacks. This
/// port has no editor container (`State::redraw` draws the editor or one overlay in its place), so
/// the host is one struct answering for both flows: the shared [`FlowUi`] seam and `/bug`'s
/// background summary step.
struct FlowHost {
    state: Rc<RefCell<State>>,
    tui: Rc<Renderer>,
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
}

impl FlowHost {
    /// A host for `state`, which already owns the TUI handle and the agent-thread sender.
    fn new(state: &Rc<RefCell<State>>) -> Self {
        let (tui, commands) = {
            let state = state.borrow();
            (Rc::clone(&state.tui), state.commands.clone())
        };
        Self {
            state: Rc::clone(state),
            tui,
            commands,
        }
    }
}

impl FlowUi for FlowHost {
    fn show(&mut self, component: SharedComponent) {
        {
            let mut state = self.state.borrow_mut();
            state.selector = Some(Rc::clone(&component));
            state.redraw();
        }
        self.tui.set_focus(Some(component));
    }

    fn restore_editor(&mut self) {
        {
            let mut state = self.state.borrow_mut();
            state.selector = None;
            state.redraw();
        }
        let editor = Rc::clone(&self.state.borrow().editor_slot);
        self.tui.set_focus(Some(editor));
    }

    fn status(&mut self, message: &str) {
        let mut state = self.state.borrow_mut();
        state.viewport.push_info(message.to_owned());
        state.redraw();
    }

    fn error(&mut self, message: &str) {
        let mut state = self.state.borrow_mut();
        state.viewport.push_error(format!("Error: {message}"));
        state.redraw();
    }
}

impl BugReportHost for FlowHost {
    fn summarize(&mut self, hint: Option<String>) {
        let _ = self.commands.send(Command::BugSummary(hint));
    }
}

/// Sets the dim status line and repaints, which is what a flow does before it has a component.
fn set_status(state: &Rc<RefCell<State>>, message: &str) {
    let mut state = state.borrow_mut();
    state.status = Some(message.to_owned());
    state.redraw();
}

/// The tools the model saw, in the shape the `dpi.share` trailing entry records.
fn share_tools(session: &AgentSession) -> Vec<ShareToolSchema> {
    session
        .agent()
        .state()
        .tools
        .iter()
        .map(|tool| ShareToolSchema {
            name: tool.name().to_owned(),
            description: tool.description().to_owned(),
            parameters: JsonValue::Object(tool.parameters().clone()),
        })
        .collect()
}

/// The wall clock the flows stamp their exports and reports with.
fn epoch_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64)
}

/// Runs `/share` on the UI thread, `session-share.ts`'s `shareSession`.
///
/// The exporter keeps the session's own manager and state, so the gist's document is the branch the
/// user is looking at. The Radius token the runtime resolves and the artifact POST over the shared
/// fetch are supplied when a model runtime is present; without one a `radius` destination answers the
/// original's `RADIUS_NOT_CONFIGURED` line, and `auto` falls through to the gist, which is what the
/// original does when no credential is configured.
fn run_share(
    state: &Rc<RefCell<State>>,
    manager: Option<&Arc<SessionManager>>,
    settings: Option<&AppSettings>,
    model_runtime: Option<&Arc<ModelRuntime>>,
) {
    let Some(manager) = manager else {
        set_status(state, "Sharing needs the session's manager");
        return;
    };
    let session = state.borrow().completion_session.clone();
    let destination = settings
        .and_then(|settings| {
            AppSettings::manager(&settings.cwd, &settings.agent_dir, settings.trusted)
                .string_at("sessionShareDestination")
        })
        .and_then(|value| SessionShareDestination::parse(&value))
        .unwrap_or_default();
    let tools = share_tools(&session);
    let system_prompt = session.system_prompt();
    let cwd = manager.cwd();
    let agent_state = session.agent().state();
    let mut host = FlowHost::new(state);
    let mut exporter = |path: &Path, theme: Option<&str>| {
        export_session_html(manager.as_ref(), Some(&agent_state), path, theme)
    };
    let mut gh = SystemGh;
    // The Radius arms: the token the runtime resolves (anonymous when unconfigured) and the
    // artifact POST over the shared reqwest fetch. Both run on a helper thread with its own
    // runtime, because this flow owns the UI thread inside the mode's `block_on`.
    let fetch = std::sync::Arc::new(dpi_mcp::fetch_reqwest::ReqwestFetch::new());
    let radius_token: Option<String> = model_runtime.and_then(|runtime| {
        let runtime = Arc::clone(runtime);
        crate::core::bug_report_upload::with_helper_runtime(move |helper| {
            helper.block_on(crate::core::bug_report_upload::resolve_radius_token(
                &runtime,
            ))
        })
        .flatten()
    });
    let mut upload_radius = radius_token.clone().map(|token| {
        let fetch = Arc::clone(&fetch);
        move |auth: &str, bytes: &[u8], gateway: &str| -> RadiusUploadResult {
            debug_assert_eq!(auth, token.as_str());
            let body = bytes.to_vec();
            let gateway = gateway.to_owned();
            let token = token.clone();
            let fetch = Arc::clone(&fetch);
            let outcome = crate::core::bug_report_upload::with_helper_runtime(move |helper| {
                helper.block_on(post_radius_artifact(&fetch, &token, &gateway, &body))
            });
            match outcome {
                Some(Ok(canonical_url)) => RadiusUploadResult::Uploaded { canonical_url },
                Some(Err(message)) => RadiusUploadResult::Failed(message),
                None => RadiusUploadResult::Unavailable,
            }
        }
    });
    let mut context = SessionShareContext {
        session_manager: manager.as_ref(),
        system_prompt: &system_prompt,
        tools: &tools,
        destination,
        cwd: &cwd,
        radius_token: radius_token.as_deref(),
        ui: &mut host,
        gh: &mut gh,
        upload_radius: upload_radius
            .as_mut()
            .map(|uploader| uploader as &mut dyn FnMut(&str, &[u8], &str) -> RadiusUploadResult),
        export_html: Some(&mut exporter),
    };
    share_session(&mut context, epoch_ms());
}

/// Posts one session JSONL archive to the Radius artifact endpoint: `POST
/// {gateway}/v1/artifacts?visibility=organization&title=Pi+session`, the `session-share.ts`
/// `tryShareViaRadius` request. The share flow resolves the token, so this takes it directly.
async fn post_radius_artifact(
    fetch: &dpi_mcp::fetch_reqwest::ReqwestFetch,
    token: &str,
    gateway: &str,
    body: &[u8],
) -> Result<String, String> {
    use dpi_mcp::http::{HeaderMap, McpFetch, McpHttpRequest};
    let url = format!("{gateway}/v1/artifacts?visibility=organization&title=dpi%20session");
    let url = url::Url::parse(&url)
        .map_err(|error| format!("Failed to upload Radius artifact: {error}"))?;
    let mut headers = HeaderMap::new();
    headers.append("Authorization", &format!("Bearer {token}"));
    headers.append("Content-Type", "application/x-ndjson");
    let mut response = fetch
        .fetch(McpHttpRequest {
            method: "POST",
            url,
            headers,
            body: Some(body.to_vec()),
            signal: None,
        })
        .await
        .map_err(|error| format!("Failed to upload Radius artifact: {error}"))?;
    let mut text = Vec::new();
    if let Some(mut stream) = response.body.take() {
        use tokio::sync::mpsc::Receiver;
        let body_stream: &mut Receiver<Result<Vec<u8>, dpi_mcp::error::McpError>> = &mut stream;
        while let Some(chunk) = body_stream.recv().await {
            text.extend_from_slice(
                &chunk.map_err(|error| format!("Failed to upload Radius artifact: {error}"))?,
            );
        }
    }
    let json: serde_json::Value = serde_json::from_slice(&text).unwrap_or(serde_json::Value::Null);
    let canonical = json
        .get("artifact")
        .and_then(|artifact| artifact.get("canonical_url"))
        .and_then(serde_json::Value::as_str);
    if response.is_ok() {
        if let Some(url) = canonical {
            return Ok(url.to_owned());
        }
    }
    let detail = json
        .get("error")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HTTP {}", response.status));
    Err(format!("Failed to upload Radius artifact: {detail}"))
}

/// Starts `/bug` on the UI thread: one [`BugReportRun`], then the flow's own dialogs.
///
/// Every input `collectBugReportMetadata` reads comes from the live session, the settings documents
/// or the loaded-resource list; the upload runs through `core::bug_report_upload` over the shared
/// fetch when a model runtime is present, which is what makes an upload delivery succeed or report
/// the gateway's own failure instead of `UPLOAD_UNAVAILABLE`.
#[allow(clippy::too_many_arguments)]
fn start_bug(
    state: &Rc<RefCell<State>>,
    manager: Option<&Arc<SessionManager>>,
    settings: Option<&AppSettings>,
    model_runtime: Option<&Arc<ModelRuntime>>,
    extensions: Vec<ExtensionDescription>,
    extension_errors: Vec<(String, String)>,
    hint: Option<String>,
) {
    let Some(manager) = manager else {
        set_status(state, "Bug reporting needs the session's manager");
        return;
    };
    let session = state.borrow().completion_session.clone();
    let mut report = BugReportSession::new(Arc::clone(manager));
    report.system_prompt = session.system_prompt();
    report.tools = share_tools(&session);
    report.message_count = session.messages().len();
    report.model = session.model();
    report.thinking_level = session.thinking_level();
    report.provider = report
        .model
        .as_ref()
        .zip(model_runtime.map(Arc::as_ref))
        .and_then(|(model, runtime)| provider_description(runtime, model));
    let external_editor = settings.and_then(|settings| {
        let manager = AppSettings::manager(&settings.cwd, &settings.agent_dir, settings.trusted);
        report.global_settings = JsonValue::from(manager.global_settings().clone());
        report.project_settings = JsonValue::from(manager.project_settings().clone());
        manager.string_at("externalEditor")
    });
    report.extensions = extensions;
    report.extension_errors = extension_errors;
    // The upload arm: the Radius token the runtime resolves (anonymous when unconfigured) posted
    // as multipart over the shared reqwest fetch, on a helper thread with its own runtime -
    // this flow owns the UI thread inside the mode's `block_on`.
    let upload: Option<BugReportUploader> = model_runtime.map(|runtime| {
        let runtime = Arc::clone(runtime);
        let fetch = Arc::new(dpi_mcp::fetch_reqwest::ReqwestFetch::new());
        Box::new(
            move |bundle: &crate::core::bug_report::BugReportBundle| -> Result<String, String> {
                use crate::core::bug_report::bug_report_files;
                let runtime = Arc::clone(&runtime);
                let fetch = Arc::clone(&fetch);
                let files = bug_report_files(bundle);
                let outcome = crate::core::bug_report_upload::with_helper_runtime(move |helper| {
                    helper.block_on(async move {
                        let token =
                            crate::core::bug_report_upload::resolve_radius_token(&runtime).await;
                        crate::core::bug_report_upload::upload_bug_report(
                            fetch.as_ref(),
                            &files,
                            token.as_deref(),
                            None,
                        )
                        .await
                    })
                });
                match outcome {
                    Some(result) => result,
                    None => Err("Bug report upload failed: no runtime".to_owned()),
                }
            },
        ) as BugReportUploader
    });
    let keybindings = Rc::clone(&state.borrow().keybindings);
    let run = Rc::new(RefCell::new(BugReportRun::new(
        report,
        hint.as_deref(),
        keybindings,
        external_editor.as_deref(),
        upload,
        epoch_ms(),
    )));
    state.borrow_mut().bug_run = Some(Rc::clone(&run));
    let host = Rc::new(RefCell::new(FlowHost::new(state))) as Rc<RefCell<dyn BugReportHost>>;
    run_bug_report(run, host);
}

/// The loaded extensions a `/bug` report describes, `describeExtension`'s inputs.
///
/// `AppResources` keeps the resolved paths but not the loader's registry records, so each path's
/// provenance is the loader's own default for it; a `hidden` flag an extension declared is not
/// retained and the report lists the extension.
fn extension_descriptions(
    resources: &AppResources,
    cwd: &str,
    agent_dir: &str,
) -> Vec<ExtensionDescription> {
    // The loader's own record, which carries a package's provenance and the scope an extension was
    // discovered under; a path with no record falls back to the default for its location.
    let records: std::collections::BTreeMap<String, (crate::core::source_info::SourceInfo, bool)> =
        resources
            .extension_records()
            .into_iter()
            .map(|(path, info, hidden)| (path, (info, hidden)))
            .collect();
    resources
        .extension_paths()
        .into_iter()
        .map(|path| {
            let (source, hidden) = records.get(&path).cloned().unwrap_or_else(|| {
                (
                    crate::core::resource_loader::default_source_info_for_path(
                        &path, agent_dir, cwd,
                    ),
                    false,
                )
            });
            ExtensionDescription {
                path: source.path,
                source: source.source,
                scope: source.scope.as_str().to_owned(),
                origin: source.origin.as_str().to_owned(),
                hidden,
            }
        })
        .collect()
}

/// The system prompt `/bug`'s summary is written with, `BUG_SUMMARY_SYSTEM_PROMPT`.
const BUG_SUMMARY_SYSTEM_PROMPT: &str = "You are helping a user file a bug report about dpi, the coding agent they are talking to. You will be shown the conversation transcript. Write a report for the dpi developers describing what the user was doing and what went wrong.\n\nDo NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the report.";

/// The section list the summary answers with, `BUG_SUMMARY_INSTRUCTIONS`.
const BUG_SUMMARY_INSTRUCTIONS: &str = "Write the bug report in Markdown with these sections:\n\n## What the user was doing\nOne short paragraph.\n\n## What went wrong\nConcrete description of the failure: wrong output, errors, hangs, tool failures, unexpected behavior. Quote error messages and tool output verbatim where they exist.\n\n## Steps to reproduce\nNumbered list, as specific as the transcript allows.\n\n## Relevant details\nTool calls involved, files touched, model behavior, anything else that helps a developer reproduce or locate the problem.\n\nDo not include file contents, secrets, or credentials from the transcript; refer to files by path only. Keep the report factual and concise.";

/// `generateBugReportSummary`: the report a model writes when the transcript is not attached.
///
/// It runs on the agent thread through the session's own transport and auth, which is the original's
/// `summarizeForBugReport`. The message selection, the prompt, the token cap and every failure line
/// are the original's; the transport has no per-request signal here, so a cancellation is observed
/// only around the request.
async fn generate_bug_report_summary(
    session: &AgentSession,
    stream: &dyn StreamFn,
    hint: Option<&str>,
) -> Result<String, String> {
    let model = session
        .model()
        .ok_or_else(|| "No model selected".to_owned())?;
    let signal = dpi_ai_core::CancelToken::new();
    let auth = session.summarization_auth(&model, &signal).await;
    let messages = session.messages();
    let context_window = if model.context_window.get() > 0.0 {
        model.context_window.get()
    } else {
        128_000.0
    };
    let budget = (context_window * 0.6).floor();
    let mut selected: Vec<dpi_agent::AgentMessage> = Vec::new();
    let mut tokens = 0.0;
    for message in messages.iter().rev() {
        let next = crate::core::compaction::estimate::estimate_tokens(message);
        if !selected.is_empty() && tokens + next > budget {
            break;
        }
        selected.push(message.clone());
        tokens += next;
    }
    selected.reverse();

    let hint = hint.map(str::trim).filter(|hint| !hint.is_empty());
    let conversation = crate::core::compaction::utils::serialize_conversation(
        &crate::messages::convert_to_llm(&selected),
    );
    let mut parts: Vec<String> = Vec::new();
    if selected.len() < messages.len() {
        parts.push(format!(
            "Note: only the last {} of {} messages are shown.",
            selected.len(),
            messages.len()
        ));
    }
    parts.push(format!("<conversation>\n{conversation}\n</conversation>"));
    if let Some(hint) = hint {
        parts.push(format!("<user-report>\n{hint}\n</user-report>"));
    }
    parts.push(BUG_SUMMARY_INSTRUCTIONS.to_owned());
    let prompt = parts.join("\n\n");

    let context = dpi_ai_core::normalize_context(dpi_ai_core::context::Context {
        system_prompt: Some(BUG_SUMMARY_SYSTEM_PROMPT.to_owned()),
        messages: vec![dpi_ai_core::Message::User(dpi_ai_core::UserMessage {
            role: dpi_ai_core::message::UserRole::User,
            content: dpi_ai_core::message::UserContent::Blocks(vec![
                dpi_ai_core::content::UserContentBlock::Text(dpi_ai_core::TextContent::new(prompt)),
            ]),
            timestamp: dpi_ai_core::JsNumber::new(epoch_ms()),
            extra: Default::default(),
        })],
        tools: None,
        extra: Default::default(),
    });

    let headers = auth.headers.as_ref().map(|items| {
        let mut map = dpi_ai_core::ProviderHeaders::new();
        for (name, value) in items {
            map.insert(name.clone(), Some(value.clone()));
        }
        map
    });
    let env = auth.env.as_ref().map(|items| {
        let mut map = dpi_ai_core::ProviderEnv::new();
        for (name, value) in items {
            map.insert(name.clone(), value.clone());
        }
        map
    });
    let model_max_tokens = model.max_tokens.get();
    let max_tokens = 4096.0_f64.min(if model_max_tokens > 0.0 {
        model_max_tokens
    } else {
        4096.0
    });
    let reasoning = crate::core::agent_session::hooks::thinking_level_option(auth.thinking_level)
        .filter(|_| model.reasoning);
    let options = dpi_ai_core::SimpleStreamOptions {
        api_key: auth.api_key.clone(),
        headers,
        env,
        max_tokens: Some(dpi_ai_core::JsNumber::new(max_tokens)),
        session_id: Some(session.session_id()),
        cache_retention: Some(dpi_ai_core::CacheRetention::None),
        reasoning,
        ..dpi_ai_core::SimpleStreamOptions::default()
    };
    let retry_settings = session.settings().retry_settings();
    let retry = dpi_ai::RetryPolicy {
        enabled: retry_settings.enabled,
        max_retries: f64::from(retry_settings.max_retries),
        base_delay_ms: retry_settings.base_delay_ms,
        max_agent_delay_ms: Some(retry_settings.max_agent_delay_ms),
    };
    let response = dpi_ai::assistant_retry::retry_assistant_call(
        || {
            let options = options.clone();
            let context = context.clone();
            let model = model.clone();
            async move {
                let response = stream.stream(&model, context, options).await;
                let message = loop {
                    if response.is_finished() {
                        break response.result().unwrap_or_else(empty_bug_summary_response);
                    }
                    tokio::task::yield_now().await;
                };
                Ok::<_, std::convert::Infallible>(message)
            }
        },
        Some(&retry),
        Some(&signal),
        None,
        &dpi_ai::retry::TokioSleeper,
    )
    .await
    .unwrap_or_else(|never| match never {});

    if response.stop_reason == dpi_ai_core::StopReason::Aborted {
        return Err("Bug report summary was cancelled".to_owned());
    }
    if let Some(failure) = crate::core::compaction::compaction::get_summarization_failure(
        &response,
        "Bug report summary",
    ) {
        return Err(failure);
    }
    if response
        .content
        .iter()
        .any(|block| matches!(block, dpi_ai_core::content::AssistantContent::ToolCall(_)))
    {
        return Err("Bug report summary attempted to call a tool".to_owned());
    }
    let text = response
        .content
        .iter()
        .filter_map(|block| match block {
            dpi_ai_core::content::AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned();
    if text.is_empty() {
        return Err("Bug report summary was empty".to_owned());
    }
    Ok(text)
}

/// The message a stream that produced nothing is reported as, which the failure mapping reads.
fn empty_bug_summary_response() -> dpi_ai_core::AssistantMessage {
    let mut message = dpi_ai_core::AssistantMessage::pending(
        dpi_ai_core::Api::from("unknown"),
        dpi_ai_core::ProviderId::from("unknown"),
        "unknown",
        dpi_ai_core::JsNumber::new(0.0),
    );
    message.stop_reason = dpi_ai_core::StopReason::Error;
    message.error_message = Some("the provider returned no message".to_owned());
    message
}

/// Mounts the login dialog and asks the agent thread to run the flow.
///
/// The dialog replaces the editor (`editorContainer` in the original). Its `ui` host is absent because
/// the port's renderer does not implement `ThemeTuiHost`; the loop repaints every frame anyway.
fn start_login(
    state: &Rc<RefCell<State>>,
    row: &AuthSelectorProvider,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
) {
    let weak = Rc::downgrade(state);
    let on_complete = Box::new(move |success: bool, _message: Option<&str>| {
        if !success && let Some(state) = weak.upgrade() {
            state.borrow_mut().login_cancelled = true;
        }
    });
    let dialog = LoginDialogComponent::new(None, &row.id, on_complete, Some(&row.name), None);
    let cancel = dialog.cancel_token().clone();
    let dialog = Rc::new(RefCell::new(dialog));
    let component = Rc::clone(&dialog) as SharedComponent;
    {
        let mut state = state.borrow_mut();
        state.auth_dialog = Some(dialog);
        state.pending_login_cancel = Some(cancel.clone());
        state.login_cancelled = false;
        state.pending_auth_reply = None;
        state.pending_dialog_input = None;
    }
    mount_component(state, component);
    let _ = commands.send(Command::LoginProvider {
        provider_id: row.id.clone(),
        provider_name: row.name.clone(),
        auth_type: row.auth_type,
        cancel,
    });
}

/// How a provider login ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginOutcome {
    /// A credential was stored.
    Committed,
    /// The provider is configured outside dpi: its flow had nothing to ask.
    Ambient,
}

/// `AuthInteraction` over the UI thread's channel.
///
/// The flow runs on the agent thread because it awaits the network; a prompt is a message to the UI and
/// a oneshot back, which is the port's equivalent of the original's `prompt` callback returning a promise
/// the mounted dialog resolves.
struct UiAuthInteraction {
    updates: std::sync::mpsc::Sender<Update>,
    cancel: dpi_ai_core::CancelToken,
}

fn login_cancelled_error() -> ModelsError {
    ModelsError::new(ModelsErrorCode::Auth, "Login cancelled")
}

#[async_trait]
impl AuthInteraction for UiAuthInteraction {
    async fn prompt(&self, prompt: &AuthPrompt) -> Result<String, ModelsError> {
        if self.cancel.is_cancelled() {
            return Err(login_cancelled_error());
        }
        let (reply, answer) = tokio::sync::oneshot::channel();
        if self
            .updates
            .send(Update::AuthPrompt {
                prompt: prompt.clone(),
                reply,
            })
            .is_err()
        {
            return Err(login_cancelled_error());
        }
        match answer.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(message)) => Err(ModelsError::new(ModelsErrorCode::Auth, message)),
            Err(_) => Err(login_cancelled_error()),
        }
    }

    fn notify(&self, event: AuthEvent) {
        let _ = self.updates.send(Update::AuthEvent(event));
    }
}

/// `ModelRuntime.login`: run the provider's flow and commit the credential.
async fn run_provider_login(
    runtime: &ModelRuntime,
    provider_id: &str,
    auth_type: AuthType,
    interaction: &UiAuthInteraction,
    device_id: &str,
) -> Result<LoginOutcome, String> {
    let Some(provider) = runtime.get_provider(provider_id) else {
        return Err(format!("Unknown provider \"{provider_id}\""));
    };
    let credential = match auth_type {
        AuthType::OAuth => {
            let Some(oauth) = provider.auth.oauth.as_ref() else {
                return Err(format!("{} has no OAuth login flow", provider.name));
            };
            let options = dpi_ai::auth::LoginOptions {
                device_id: Some(device_id.to_owned()),
                agent_name: Some(auth_menu::agent_name()),
            };
            oauth
                .login(interaction, Some(&options))
                .await
                .map(dpi_ai::auth::Credential::from)
                .map_err(|error| error.message)?
        }
        AuthType::ApiKey => {
            let Some(api_key) = provider.auth.api_key.as_ref() else {
                return Err(format!("{} has no API key login flow", provider.name));
            };
            match api_key.login(interaction).await {
                Ok(Some(credential)) => dpi_ai::auth::Credential::from(credential),
                // The original's ambient case: a provider whose auth is configured elsewhere has no
                // interactive login, and it shows an informational dialog instead of failing.
                Ok(None) => return Ok(LoginOutcome::Ambient),
                Err(error) => return Err(error.message),
            }
        }
    };
    runtime
        .commit_credential(
            provider_id,
            crate::core::model_runtime::CredentialOperation::Login,
            Some(&credential),
        )
        .await
        .map_err(|error| error.message())?;
    Ok(LoginOutcome::Committed)
}

/// `ensureTool("fd")` and `ensureTool("rg")`, concurrently, as the original runs them.
///
/// `run_with` is synchronous and already inside the runtime `main` built, so awaiting here would be a
/// nested `block_on`. The two calls therefore run on a helper thread with its own current-thread runtime
/// and this waits for both, which is the original's `await Promise.all`: no input is accepted and no
/// initial message is rendered until the tools are settled. A tool that already resolves reports nothing.
fn ensure_managed_tools() -> Vec<crate::utils::tools_manager::ToolStatus> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let statuses = runtime.block_on(async {
            let info = crate::config::PackageInfo::defaults();
            // `getBinDir`, not `getToolsDir`: the managed binaries (fd, rg) live beside the agent
            // directory's `bin`, and a probe of `tools` finds nothing and warns about it.
            let tools_dir = crate::config::get_bin_dir(&info);
            let offline = crate::utils::tools_manager::is_offline_mode_enabled(
                std::env::var("DPI_OFFLINE").ok().as_deref(),
            );
            let target = crate::utils::tools_manager::HostTarget::host();
            let user_agent = crate::utils::dpi_user_agent::get_dpi_user_agent(
                crate::config::MIRRORED_VERSION,
                None,
            );
            let fetch = LiveManagementFetch::new();
            let tools_dir = Path::new(&tools_dir);
            let (fd, rg) = tokio::join!(
                crate::utils::tools_manager::ensure_tool(
                    crate::utils::tools_manager::Tool::Fd,
                    &fetch,
                    tools_dir,
                    &target,
                    offline,
                    &user_agent,
                    crate::utils::tools_manager::command_exists,
                ),
                crate::utils::tools_manager::ensure_tool(
                    crate::utils::tools_manager::Tool::Rg,
                    &fetch,
                    tools_dir,
                    &target,
                    offline,
                    &user_agent,
                    crate::utils::tools_manager::command_exists,
                ),
            );
            let mut statuses = Vec::new();
            for result in [fd, rg] {
                let ensured = match result {
                    Ok(ensured) | Err(ensured) => ensured,
                };
                statuses.extend(ensured.statuses);
            }
            statuses
        });
        let _ = sender.send(statuses);
    });
    receiver.recv().unwrap_or_default()
}

/// A [`crate::utils::management_http::ManagementFetch`] over `dpi-mcp`'s reqwest client.
///
/// The crate has no HTTP client of its own (see the management-http docs); `dpi-mcp`'s `http` feature
/// already ships a reqwest-backed fetch, so a GET is built here and its body collected. Only GET is
/// needed: `ensureTool` reads a release redirect and downloads an asset.
struct LiveManagementFetch {
    client: dpi_mcp::fetch_reqwest::ReqwestFetch,
}

impl LiveManagementFetch {
    fn new() -> Self {
        Self {
            client: dpi_mcp::fetch_reqwest::ReqwestFetch::new(),
        }
    }
}

impl crate::utils::management_http::ManagementFetch for LiveManagementFetch {
    fn fetch(
        &self,
        request: &crate::utils::management_http::FetchRequest,
        attempt_timeout: Option<u64>,
    ) -> crate::utils::management_http::FetchFuture<'_> {
        use dpi_mcp::http::{HeaderMap, McpFetch, McpHttpRequest};

        let request = request.clone();
        let client = self.client.clone();
        Box::pin(async move {
            use crate::utils::management_http::{FetchError, FetchResponse};

            let url = url::Url::parse(&request.url)
                .map_err(|error| FetchError::Transport(error.to_string()))?;
            let headers = HeaderMap::from_pairs(
                request
                    .headers
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str())),
            );
            let http_request = McpHttpRequest {
                method: "GET",
                url,
                headers,
                body: None,
                signal: None,
            };
            let run = async {
                let mut response = client
                    .fetch(http_request)
                    .await
                    .map_err(|error| FetchError::Transport(error.to_string()))?;
                let status = response.status;
                let mut body = Vec::new();
                if let Some(mut stream) = response.body.take() {
                    while let Some(chunk) = stream.recv().await {
                        body.extend(
                            chunk.map_err(|error| FetchError::Transport(error.to_string()))?,
                        );
                    }
                }
                Ok(FetchResponse { status, body })
            };
            match attempt_timeout {
                Some(timeout) => {
                    match tokio::time::timeout(std::time::Duration::from_millis(timeout), run).await
                    {
                        Ok(result) => result,
                        Err(_) => Err(FetchError::AttemptTimedOut),
                    }
                }
                None => run.await,
            }
        })
    }
}

/// The sink commands write through: each call becomes an update the UI thread turns into a line.
struct SinkSender(std::sync::mpsc::Sender<Update>);

impl CommandSink for SinkSender {
    fn status_pair(&self, accent: &str, muted: &str) {
        let _ = self.0.send(Update::InfoPair {
            accent: accent.to_owned(),
            muted: muted.to_owned(),
        });
    }

    fn status(&self, message: &str) {
        let _ = self
            .0
            .send(Update::Line(LineKind::Status, message.to_owned()));
    }

    fn warning(&self, message: &str) {
        let _ = self
            .0
            .send(Update::Line(LineKind::Warning, message.to_owned()));
    }

    fn error(&self, message: &str) {
        let _ = self
            .0
            .send(Update::Line(LineKind::Error, message.to_owned()));
    }

    fn section(&self, title: &str, body: &str, frame: Frame) {
        let _ = self.0.send(Update::Section {
            title: title.to_owned(),
            body: body.to_owned(),
            frame,
        });
    }
}

/// The system clipboard, through the ported clipboard command.
struct SystemClipboard;

#[async_trait]
impl Clipboard for SystemClipboard {
    async fn copy(&self, text: &str) -> Result<(), String> {
        crate::utils::clipboard::copy_to_clipboard(text).await
    }
}

/// The tag a command's description is prefixed with in the palette, `getAutocompleteSourceTag` +
/// `prefixAutocompleteDescription`.
///
/// A built-in's command is untagged, like the built-in commands themselves; everything else carries
/// `[u]`, `[p]` or `[t]` for its scope, with the package name after it for a non-local source, so a
/// user can tell their own `npm:` extension's `/goal` from a project's.
fn prefix_autocomplete_description(
    description: &str,
    source_info: &crate::core::source_info::SourceInfo,
) -> Option<String> {
    let tag = autocomplete_source_tag(source_info);
    let description = description.trim();
    match tag {
        None if description.is_empty() => None,
        None => Some(description.to_owned()),
        Some(tag) if description.is_empty() => Some(format!("[{tag}]")),
        Some(tag) => Some(format!("[{tag}] {description}")),
    }
}

/// The scope/source tag a command or template shows, `getAutocompleteSourceTag`.
///
/// The rule lives in `core::source_info` so a host that reports provenance without the interactive
/// mode answers the same way; this is the palette's spelling of it.
fn autocomplete_source_tag(source_info: &crate::core::source_info::SourceInfo) -> Option<String> {
    crate::core::source_info::get_autocomplete_source_tag(source_info)
}

fn live_editor_theme(theme: Rc<RefCell<Arc<Theme>>>) -> EditorTheme {
    let paint = |token: &'static str| {
        let theme = Rc::clone(&theme);
        Rc::new(move |text: &str| theme.borrow().fg(token, text))
            as dpi_tui::components::style::Painter
    };
    let accent = paint("accent");
    let muted = paint("muted");
    EditorTheme {
        border_color: paint("borderMuted"),
        select_list: dpi_tui::components::select_list::SelectListTheme {
            selected_prefix: Rc::clone(&accent),
            selected_text: accent,
            description: Rc::clone(&muted),
            scroll_info: Rc::clone(&muted),
            no_match: muted,
        },
    }
}

fn completion_provider(
    session: &AgentSession,
    settings: Option<&AppSettings>,
) -> CombinedAutocompleteProvider {
    // Every builtin command, as `getAvailableCommands()` offers them: the menu is the user's way to
    // discover and run a command, so a command missing here is one they cannot type without knowing it
    // verbatim - and, worse, a fuzzy skill match can win the Enter that would have run it.
    let mut commands: Vec<CommandEntry> =
        crate::core::slash_commands::builtin_slash_commands(crate::config::DEFAULT_APP_NAME)
            .into_iter()
            .map(|command| {
                let mut slash =
                    SlashCommand::new(command.name).with_description(command.description);
                slash.argument_hint = command.argument_hint;
                if slash.name == "model" {
                    let models = Arc::clone(&session.dependencies().models);
                    slash.get_argument_completions = Some(Box::new(move |prefix| {
                        let matches = dpi_tui::fuzzy::fuzzy_filter(
                            models.available_models(),
                            prefix,
                            |model| format!("{} {} {}", model.provider, model.id, model.name),
                        );
                        Some(
                            matches
                                .into_iter()
                                .map(|model| {
                                    AutocompleteItem::new(
                                        format!("{}/{}", model.provider, model.id),
                                        model.id,
                                    )
                                    .with_description(model.provider.to_string())
                                })
                                .collect(),
                        )
                    }));
                } else if slash.name == "thinking" {
                    let session = session.clone();
                    slash.get_argument_completions = Some(Box::new(move |prefix| {
                        let levels = session.available_thinking_levels();
                        Some(
                            dpi_tui::fuzzy::fuzzy_filter(levels, prefix, |level| {
                                dpi_ai::models::thinking_level_name(*level).to_owned()
                            })
                            .into_iter()
                            .map(|level| {
                                let name = dpi_ai::models::thinking_level_name(level);
                                AutocompleteItem::new(name, name)
                            })
                            .collect(),
                        )
                    }));
                }
                CommandEntry::Command(slash)
            })
            .collect();
    commands.extend(session.prompt_templates().into_iter().map(|template| {
        CommandEntry::Command(
            SlashCommand::new(template.name).with_description(template.description),
        )
    }));
    // Extension commands, after the built-ins and the prompt templates and before the skills, which
    // is the original's order (`[...slashCommands, ...templateCommands, ...extensionCommands,
    // ...skillCommandList]`). A name a built-in already owns is skipped: the built-in wins the
    // keystroke, and the original reports the clash as a diagnostic instead of listing it twice.
    let builtin_names: Vec<String> = commands
        .iter()
        .map(|entry| entry.name().to_owned())
        .collect();
    commands.extend(
        session
            .dependencies()
            .extensions
            .commands()
            .into_iter()
            .filter(|command| !builtin_names.contains(&command.name))
            .map(|command| {
                let description =
                    prefix_autocomplete_description(&command.description, &command.source_info);
                let mut slash = SlashCommand::new(command.name);
                if let Some(description) = description {
                    slash = slash.with_description(description);
                }
                // The original copies the registration's own `getArgumentCompletions` onto the row,
                // which is what makes `/sudo status` offer its menu - and what makes the editor
                // consume the Enter that confirms an exact match instead of submitting it.
                if let Some(completions) = command.argument_completions {
                    slash = slash
                        .with_argument_completions(Box::new(move |prefix| completions(prefix)));
                }
                CommandEntry::Command(slash)
            }),
    );
    if settings.is_none_or(|settings| {
        settings
            .data
            .lock()
            .expect("settings lock")
            .enable_skill_commands
    }) {
        commands.extend(
            session
                .dependencies()
                .resources
                .skills()
                .into_iter()
                .map(|skill| {
                    CommandEntry::Command(
                        SlashCommand::new(format!("skill:{}", skill.name))
                            .with_description(skill.description),
                    )
                }),
        );
    }
    let mut provider = CombinedAutocompleteProvider::new(commands, session.store().cwd());
    let info = crate::config::PackageInfo::defaults();
    let tools_dir = crate::config::get_bin_dir(&info);
    if let Some(path) = crate::utils::tools_manager::get_tool_path(
        crate::utils::tools_manager::Tool::Fd,
        Path::new(&tools_dir),
        &crate::utils::tools_manager::command_exists,
    ) {
        provider = provider.with_file_search(Box::new(FdFileSearch::new(path)));
    }
    provider
}

/// Runs what a command asked the host to do.
///
/// The session replacements are re-dispatched as `Command`s rather than performed here, so the one place
/// that calls the runtime stays on the agent loop. `/share` and `/bug` are UI flows: they can only run on
/// the thread that owns the components, so they become requests the loop picks up.
async fn run_host_action(
    action: HostAction,
    session: &AgentSession,
    sink: &dyn CommandSink,
    sender: &std::sync::mpsc::Sender<Update>,
    commands: &tokio::sync::mpsc::UnboundedSender<Command>,
) {
    match action {
        HostAction::Open(selector) => {
            let _ = sender.send(Update::OpenSelector(selector));
        }
        HostAction::New => {
            let _ = commands.send(Command::NewSession);
        }
        HostAction::Clone => {
            let _ = commands.send(Command::CloneSession);
        }
        HostAction::Import { path } => {
            let _ = commands.send(Command::ImportSession(path));
        }
        HostAction::Reload => {
            let _ = commands.send(Command::Reload);
        }
        HostAction::Share => {
            let _ = sender.send(Update::Share);
        }
        HostAction::Bug { hint } => {
            let _ = sender.send(Update::Bug(hint));
        }
        HostAction::Bash {
            command,
            exclude_from_context,
        } => {
            run_bash_command(&command, exclude_from_context, session, sink, sender).await;
        }
        HostAction::EasterEgg(egg) => {
            let _ = sender.send(Update::EasterEgg(egg));
        }
    }
}

/// Runs one shell command and records it in the session.
///
/// The output is shown when the command finishes rather than streamed: streaming needs the
/// `BashExecutionComponent`, which lives on the UI thread (`modes/interactive/bash_mode.rs`), and this
/// runs on the agent thread. The result is recorded with the session either way, so the model sees it.
async fn run_bash_command(
    command: &str,
    exclude_from_context: bool,
    session: &AgentSession,
    sink: &dyn CommandSink,
    updates: &std::sync::mpsc::Sender<Update>,
) {
    let operations =
        crate::core::tools::bash::create_local_bash_operations(session.settings().shell_path());
    let cancel = crate::modes::interactive::bash_mode::BashCancellation::new();
    let _ = updates.send(Update::BashStarted {
        command: command.to_owned(),
        exclude_from_context,
        cancel: cancel.clone(),
    });
    let mut on_chunk = |chunk: &str| {
        let _ = updates.send(Update::BashChunk(chunk.to_owned()));
    };
    let result = crate::core::bash_executor::execute_bash_with_operations(
        command,
        &session.store().cwd(),
        operations.as_ref(),
        crate::core::bash_executor::BashExecutorOptions {
            on_chunk: Some(&mut on_chunk),
            signal: Some(cancel.signal()),
        },
    )
    .await;
    match result {
        Ok(result) => {
            session.record_bash_result(
                command,
                &crate::core::agent_session::seams::BashResult {
                    output: result.output.clone(),
                    exit_code: result.exit_code.map(i64::from),
                    cancelled: result.cancelled,
                    truncated: result.truncated,
                    full_output_path: result.full_output_path.clone(),
                    full_output_error: result.full_output_error.clone(),
                },
                exclude_from_context,
            );
            // The block reaches the transcript through the update, not through `sink`: the UI owns
            // the component and renders it from the message, so writing a section too would draw the
            // command twice.
            let _ = updates.send(Update::BashFinished {
                exit_code: result.exit_code,
                cancelled: result.cancelled,
                truncated: result.truncated,
                full_output_path: result.full_output_path,
                full_output_error: result.full_output_error,
            });
        }
        Err(error) => {
            // The original's catch calls `setComplete(undefined, false)`: no status line, no cancelled
            // marker, just the error line below.
            let _ = updates.send(Update::BashFinished {
                exit_code: None,
                cancelled: false,
                truncated: false,
                full_output_path: None,
                full_output_error: None,
            });
            sink.error(&format!(
                "Bash command failed: {}",
                exec_error_message(&error)
            ));
        }
    }
}

/// Sends a session command's one-line result: a status, an error, or nothing at all when it was cancelled.
fn report_result(result: Result<Option<String>, String>, sender: &std::sync::mpsc::Sender<Update>) {
    match result {
        Ok(Some(message)) => {
            let _ = sender.send(Update::Line(LineKind::Status, message));
        }
        Ok(None) => {}
        Err(message) => {
            let _ = sender.send(Update::Line(LineKind::Error, message));
        }
    }
}

/// `ExecError`'s message, which the tool's own error strings are written from.
fn exec_error_message(error: &crate::core::tools::bash::ExecError) -> String {
    match error {
        crate::core::tools::bash::ExecError::Aborted => "Command aborted".to_owned(),
        crate::core::tools::bash::ExecError::TimedOut { timeout, .. } => {
            format!("Command timed out after {timeout} seconds")
        }
        crate::core::tools::bash::ExecError::Failed { message } => message.clone(),
    }
}

/// The error a session-changing command reports when the host was started without a runtime.
fn no_session_runtime() -> String {
    "This host started without a session runtime, so it cannot replace the session.".to_owned()
}

/// `formatDiagnostics` for the theme loader, which `showLoadedResources` prints under
/// `[Theme conflicts]`.
///
/// A diagnostic that names a file is two lines - the path, then the message indented four spaces -
/// and the message's own newlines are kept, so a schema report's "Other errors" list arrives exactly
/// as the validator wrote it. A colour-coded `error` diagnostic differs only in the token; a theme
/// warning is a `warning`. The path is shortened against `$HOME` as `formatDisplayPath` does, which is
/// what a refused theme gets: it never loaded, so it has no `SourceInfo` to name instead.
fn loaded_resource_diagnostics(
    diagnostics: &[crate::diagnostics::ResourceDiagnostic],
    theme: &Theme,
    home_dir: &str,
) -> Vec<(String, Vec<String>)> {
    use crate::diagnostics::DiagnosticLevel;

    if diagnostics.is_empty() {
        return Vec::new();
    }
    let platform = crate::utils::paths::host_path_platform();
    let lines = diagnostics
        .iter()
        .flat_map(|diagnostic| {
            let token = if diagnostic.level == DiagnosticLevel::Error {
                "error"
            } else {
                "warning"
            };
            let mut lines = Vec::with_capacity(2);
            if let Some(path) = &diagnostic.path {
                let display = crate::utils::paths::shorten_home_path(path, home_dir, platform);
                lines.push(theme.fg(token, &format!("  {display}")));
                lines.push(theme.fg(token, &format!("    {}", diagnostic.message)));
            } else {
                lines.push(theme.fg(token, &format!("  {}", diagnostic.message)));
            }
            lines
        })
        .collect();
    vec![("Theme conflicts".to_owned(), lines)]
}

/// The host loop, over any terminal. The TUI crate deliberately owns no event loop, so this polls
/// input, runs the renderer's due work and drains the agent's channel on the same thread.
// The host's ten inputs are the ten seams the original passes as one options object; grouping them
// into a struct here would only move the same list to a literal.
#[allow(clippy::too_many_arguments)]
fn run_with(
    session: AgentSession,
    terminal: Box<dyn Terminal>,
    initial: String,
    verbose: bool,
    model_runtime: Option<Arc<ModelRuntime>>,
    app_settings: Option<Arc<AppSettings>>,
    app_resources: Option<Arc<AppResources>>,
    app_store: Option<Arc<AppStore>>,
    session_slot: Option<Arc<SessionSlot>>,
    session_runtime: Option<Arc<AgentSessionRuntime>>,
    extension_runtime: Option<Arc<ExtensionRuntimeBinding>>,
    stream: Option<Arc<dyn StreamFn>>,
    requested_mode: Option<crate::cli::args::TuiMode>,
) -> Result<(), String> {
    let platform = match std::env::consts::OS {
        "macos" => NodePlatform::Darwin,
        "linux" => NodePlatform::Linux,
        "windows" => NodePlatform::Win32,
        _ => NodePlatform::Other,
    };
    let env = std::env::vars().collect();
    let agent_dir = crate::config::get_agent_dir(&crate::config::PackageInfo::defaults());
    // The startup settings view: the renderer's mode and its fullscreen options are read from the
    // same documents `/settings` writes, before the layout is built.
    let startup_store = menu_settings(&session, &agent_dir);
    let mode = renderer_mode(requested_mode, startup_store.as_ref());
    let tui = Rc::new(match mode {
        RendererMode::Regular => Renderer::Regular(TuiMainScreen::main_screen(terminal)),
        RendererMode::Fullscreen => Renderer::Fullscreen(TuiAltScreen::alt_screen_with_options(
            terminal,
            fullscreen_options(startup_store.as_ref()),
        )),
    });
    let layout = (mode == RendererMode::Fullscreen)
        .then(|| FullscreenLayout::install(tui.as_ref(), startup_store.as_ref()));
    let bindings = Rc::new(RefCell::new(KeybindingsManager::create(
        platform, &env, &agent_dir,
    )));
    dpi_tui::keybindings::set_keybindings(Rc::new(dpi_tui::keybindings::KeybindingsManager::new(
        keybindings(platform, &env),
        bindings.borrow().get_user_bindings(),
    )));
    let editor_theme = Rc::new(RefCell::new(current_theme()));
    let editor = Rc::new(RefCell::new(CustomEditor::new(
        live_editor_theme(Rc::clone(&editor_theme)),
        Rc::clone(&bindings),
        CustomEditorOptions {
            // The original builds the editor with `embedWorkingStatus: true`: the turn's loader sits
            // in the box's top border instead of a row of its own.
            embed_working_status: true,
            ..CustomEditorOptions::default()
        },
    )));
    editor
        .borrow_mut()
        .editor_mut()
        .set_autocomplete_provider(Box::new(completion_provider(
            &session,
            app_settings.as_deref(),
        )));
    editor
        .borrow_mut()
        .editor_mut()
        .set_render_handle(Some(tui.render_handle()));
    // `updateEditorBorderColor`: the editor's box is painted in the *thinking level's* colour, not
    // the muted border, and in bash mode's colour while the buffer starts with `!`. That is what made
    // the port read as uniformly darker: every rule sat at `borderMuted` where the original shows
    // `thinkingHigh`'s purple at the default level.
    {
        let bash_mode = Rc::new(std::cell::Cell::new(false));
        let border_session = session.clone();
        let mut editor_ref = editor.borrow_mut();
        let editor = editor_ref.editor_mut();
        let flag = Rc::clone(&bash_mode);
        editor.set_on_change(Box::new(move |text: &str| {
            flag.set(crate::modes::interactive::bash_mode::is_bash_mode(text));
        }));
        let flag = Rc::clone(&bash_mode);
        editor.set_border_color(Some(Rc::new(move |text: &str| {
            let theme = current_theme();
            if flag.get() {
                theme.get_bash_mode_border_color(text)
            } else {
                theme.get_thinking_border_color(border_session.thinking_level(), text)
            }
        })));
    }
    if !initial.is_empty() {
        editor.borrow_mut().editor_mut().set_text(&initial);
    }

    let (commands, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Command>();
    // `dpi.sendUserMessage()`: an extension's turn runs through this mode's own submit queue, which is
    // the thread that pumps the agent. Without it the call spawned a turn nobody drew.
    {
        use crate::core::agent_session::config::StreamingBehavior;
        let commands = commands.clone();
        crate::core::extensions::session_access::set_prompt_sink(Some(std::sync::Arc::new(
            move |text: &str, deliver_as: Option<&str>| {
                let behavior = match deliver_as {
                    Some("steer") => Some(StreamingBehavior::Steer),
                    Some("followUp") => Some(StreamingBehavior::FollowUp),
                    // `nextTurn` and an unknown spelling are a plain prompt: the session decides.
                    _ => None,
                };
                commands
                    .send(Command::Prompt(text.to_owned(), behavior))
                    .is_ok()
            },
        )));
    }
    let (sender, updates) = std::sync::mpsc::channel::<Update>();
    // `ctx.ui.notify`: the original's `notify` writes straight into the mode's line writer, so a
    // notification becomes a viewport line as the handler raises it. Without a sink the message was
    // only recorded on the bridge, which is why `/evolve` and `/sudo status` ran silently.
    if let Some(extensions) = extension_runtime.as_ref() {
        let sender = sender.clone();
        extensions.set_notification_sink(Arc::new(move |message: &str, level: &str| {
            // `showExtensionNotify`: an error is an error line, a warning a warning line, and
            // everything else a status line. All three land in the transcript for now; the original
            // draws the status one on the editor's own status surface, which this host does not have
            // a counterpart for yet.
            let update = match level {
                "error" => Update::Line(LineKind::Error, message.to_owned()),
                "warning" => Update::Line(LineKind::Warning, message.to_owned()),
                _ => Update::Line(LineKind::Status, message.to_owned()),
            };
            let _ = sender.send(update);
        }));
    }
    // `onError`: `showExtensionError` appends the failure to the chat instead of printing it. While
    // the TUI owns the screen a printed line would sit on top of the frame - it blanked the composer
    // when a `session_start` handler failed - so the row is the only honest destination.
    if let Some(extensions) = extension_runtime.as_ref() {
        let sender = sender.clone();
        extensions.set_error_sink(Arc::new(move |error| {
            // `showExtensionError`: `Extension "<path>" error: <message>`, then the handler's stack
            // dim and two cells in. The stack's first line is the message again, so it is dropped;
            // the rest are trimmed, which is what the original's `line.trim()` does.
            let label = error.path.as_deref().unwrap_or(&error.extension);
            let message = format!("Extension \"{label}\" error: {}", error.message);
            let stack = error.stack.as_deref().map(|stack| {
                stack
                    .lines()
                    .skip(1)
                    .map(|line| line.trim().to_owned())
                    .collect::<Vec<_>>()
            });
            let _ = sender.send(Update::ExtensionFailure { message, stack });
        }));
    }
    // `ctx.ui.select/confirm/input/editor`: the extension's thread blocks inside the bridge until the
    // user answers, so the request is handed to the UI loop and the answer comes back over a channel.
    // A run with no loop to answer (the mode is stopping) declines, which is the headless answer.
    if let Some(extensions) = extension_runtime.as_ref() {
        let sender = sender.clone();
        extensions.bind_dialog_sink(Box::new(move |kind: &str, request: &str| {
            let (reply, answer) = std::sync::mpsc::channel::<String>();
            let update = Update::ExtensionDialog {
                kind: kind.to_owned(),
                request: request.to_owned(),
                reply,
            };
            if sender.send(update).is_err() {
                return "{\"cancelled\":true}".to_owned();
            }
            match answer.recv_timeout(std::time::Duration::from_secs(600)) {
                Ok(answer) => answer,
                // The user quit, or the loop is gone: the original leaves the promise pending; a
                // blocking sink has to answer, and the cancel answer is the one that stops the flow.
                Err(_) => "{\"cancelled\":true}".to_owned(),
            }
        }));
    }
    // A replacement re-attaches through this hook: the runtime calls it after installing the new session,
    // and the UI thread swaps its transcript, footer and subscription for the new one.
    if let Some(runtime) = &session_runtime {
        let sender = sender.clone();
        runtime.set_rebind_session(Some(Arc::new(move |session: &AgentSession| {
            let _ = sender.send(Update::SessionReplaced(session.clone()));
        })));
    }

    let completion_settings = app_settings.clone();
    let agent = session.clone();
    let error_sender = sender.clone();
    let command_agent_dir = crate::config::get_agent_dir(&crate::config::PackageInfo::defaults());
    let ui_agent_dir = command_agent_dir.clone();
    let command_runtime = session_runtime.clone();
    // The agent thread re-dispatches the session commands it is asked to run; the UI loop keeps its own
    // sender for the selectors' answers.
    let dispatch_sender = commands.clone();
    // The agent thread's `/login`-adjacent commands and `/reload` read the settings and resources; the
    // UI loop keeps the originals for the `/share` and `/bug` flows.
    let command_settings = app_settings.clone();
    let command_resources = app_resources.clone();
    // The shared in-flight catalog refresh: concurrent `RefreshModels` commands join one refresh
    // per runtime instead of each starting a network pass (`model-catalog-refresh.ts`).
    let refresh_coordinator = std::sync::Arc::new(
        crate::modes::interactive::model_catalog_refresh::ModelCatalogRefreshCoordinator::new(),
    );
    // The startup screen's first two blocks, in the original's order: the header (logo, version,
    // key hints) and the loaded-resource listing. Both are kept apart from the chat container so
    // clearing the transcript leaves them in place.
    let quiet_startup = app_settings
        .as_ref()
        .map_or(QuietStartup::False, |settings| {
            settings
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .quiet_startup
        });
    let startup_visibility = header::startup_visibility(verbose, quiet_startup);
    let output_pad = app_settings.as_ref().map_or(1, |settings| {
        settings
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .output_pad
    });
    let header_theme = current_theme();
    let header_components = header::header_children(
        crate::config::MIRRORED_VERSION,
        Arc::clone(&header_theme),
        verbose,
        startup_visibility,
        header::terminal_supports_logo(),
    );
    let session_cwd = session.store().cwd();
    let home_dir = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    let loaded = app_resources.as_ref().map(|resources| {
        let provider: &dyn crate::core::agent_session::seams::ResourceProvider = resources.as_ref();
        header::LoadedResources {
            context_files: provider
                .context_files()
                .into_iter()
                .map(|file| file.path)
                .collect(),
            skills: provider
                .skills()
                .into_iter()
                .map(|skill| skill.name)
                .collect(),
            prompts: provider
                .prompt_templates()
                .into_iter()
                .map(|template| template.name)
                .collect(),
            extensions: resources.extension_paths(),
            diagnostics: loaded_resource_diagnostics(
                &resources.theme_diagnostics(),
                &header_theme,
                &home_dir,
            ),
        }
    });
    // `showLoadedResources({ force: false, showDiagnosticsWhenQuiet: true })`: the listing follows the
    // startup-details visibility, but a diagnostic block is rendered either way. Quiet startup hides
    // the resource sections, not the warning that a theme was refused.
    let resource_components = match &loaded {
        Some(loaded) if startup_visibility.show_details => header::loaded_resource_children(
            loaded,
            &session_cwd,
            &home_dir,
            crate::utils::paths::host_path_platform(),
            Arc::clone(&header_theme),
            verbose,
        ),
        Some(loaded) if !loaded.diagnostics.is_empty() => {
            let diagnostics_only = header::LoadedResources {
                diagnostics: loaded.diagnostics.clone(),
                ..header::LoadedResources::default()
            };
            header::loaded_resource_children(
                &diagnostics_only,
                &session_cwd,
                &home_dir,
                crate::utils::paths::host_path_platform(),
                Arc::clone(&header_theme),
                verbose,
            )
        }
        _ => Vec::new(),
    };
    let agent_thread = std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = error_sender.send(Update::Refused(error.to_string()));
                return;
            }
        };
        runtime.block_on(async move {
            // The current session: a replacement installs a new one, and every later command must use it.
            let mut agent = agent;
            while let Some(command) = receiver.recv().await {
                match command {
                    Command::Submit {
                        text,
                        columns,
                        rows,
                        screen,
                    } => {
                        let session = agent.clone();
                        let sender = error_sender.clone();
                        let commands = dispatch_sender.clone();
                        let agent_dir = command_agent_dir.clone();
                        tokio::spawn(async move {
                            let sink = SinkSender(sender.clone());
                            let clipboard = SystemClipboard;
                            let cwd = session.store().cwd();
                            let theme = current_theme();
                            let environment = CommandEnvironment {
                                cwd: &cwd,
                                agent_dir: &agent_dir,
                                app_name: crate::config::DEFAULT_APP_NAME,
                                theme_name: theme.name().map(str::to_owned),
                                terminal_columns: columns,
                                terminal_rows: rows,
                            };
                            let context = CommandContext {
                                session: &session,
                                sink: &sink,
                                clipboard: &clipboard,
                                environment: &environment,
                                rendered_lines: &screen,
                                theme: theme.as_ref(),
                            };
                            match slash::submit(&text, &context).await {
                                Dispatch::Done => {}
                                Dispatch::Prompt(text) => {
                                    let _ = sender.send(Update::Prompted(text.clone()));
                                    let behavior = session.is_streaming().then_some(
                                        crate::core::agent_session::config::StreamingBehavior::Steer,
                                    );
                                    if let Err(error) = session
                                        .prompt(
                                            &text,
                                            PromptOptions {
                                                streaming_behavior: behavior,
                                                ..PromptOptions::default()
                                            },
                                        )
                                        .await
                                    {
                                        let _ = sender.send(Update::Refused(error.to_string()));
                                    }
                                }
                                Dispatch::Host(action) => {
                                    run_host_action(action, &session, &sink, &sender, &commands)
                                        .await;
                                }
                                Dispatch::Quit => {}
                            }
                        });
                    }
                    Command::Prompt(text, behavior) => {
                        let session = agent.clone();
                        let errors = error_sender.clone();
                        tokio::spawn(async move {
                            if let Err(error) = session
                                .prompt(
                                    &text,
                                    PromptOptions {
                                        streaming_behavior: behavior,
                                        ..PromptOptions::default()
                                    },
                                )
                                .await
                            {
                                let _ = errors.send(Update::Refused(error.to_string()));
                            }
                        });
                    }
                    Command::Abort => agent.abort().await,
                    // `session.abortRetry()`: the sleep ends, the turn reports what it has.
                    Command::AbortRetry => agent.abort_retry(),
                    Command::AbortCompaction => agent.abort_compaction(),
                    Command::CycleThinking => {
                        let message = agent
                            .cycle_thinking_level(ModelMutationOptions::default())
                            .map_or_else(
                                || "Current model does not support thinking".to_owned(),
                                |level| {
                                    format!(
                                        "Thinking level: {}",
                                        dpi_ai::models::thinking_level_name(level)
                                    )
                                },
                            );
                        let _ = error_sender.send(Update::Status(message));
                    }
                    Command::SelectThinking(name, persist) => {
                        let levels = agent.available_thinking_levels();
                        match levels.iter().copied().find(|level| dpi_ai::models::thinking_level_name(*level).eq_ignore_ascii_case(&name)) {
                            Some(level) => {
                                agent.set_thinking_level(level, ModelMutationOptions { persist });
                                let label = if persist { "Default thinking level" } else { "Thinking level" };
                                let _ = error_sender.send(Update::Status(format!("{label}: {}", dpi_ai::models::thinking_level_name(level))));
                            }
                            None => {
                                let available = levels.into_iter().map(dpi_ai::models::thinking_level_name).collect::<Vec<_>>().join(", ");
                                let _ = error_sender.send(Update::Refused(format!("Unknown thinking level \"{name}\". Available levels: {available}.")));
                            }
                        }
                    }
                    Command::NavigateTree(id, summarize) => {
                        let agent = agent.clone();
                        let sender = error_sender.clone();
                        tokio::spawn(async move {
                            match agent.navigate_tree(&id, crate::core::agent_session::config::TreeNavigationOptions {
                                summarize,
                                ..Default::default()
                            }).await {
                                Ok(result) if result.cancelled => { let _ = sender.send(Update::Status("Navigation cancelled".to_owned())); }
                                Ok(result) => { let _ = sender.send(Update::TreeNavigated(agent.store().branch(), result.editor_text)); }
                                Err(error) => { let _ = sender.send(Update::Refused(error.to_string())); }
                            }
                        });
                    }
                    Command::CycleModel(direction) => {
                        let agent = agent.clone();
                        let sender = error_sender.clone();
                        tokio::spawn(async move {
                            match agent
                                .cycle_model(direction, ModelMutationOptions::default())
                                .await
                            {
                                Ok(Some(result)) => {
                                    let _ = sender.send(Update::Status(format!(
                                        "Switched to {}",
                                        result.model.name
                                    )));
                                }
                                Ok(None) => {
                                    let _ = sender.send(Update::Status(
                                        "Only one model available".to_owned(),
                                    ));
                                }
                                Err(error) => {
                                    let _ = sender.send(Update::Refused(error.to_string()));
                                }
                            }
                        });
                    }
                    Command::SelectModel(model, persist) => {
                        let agent = agent.clone();
                        let sender = error_sender.clone();
                        let settings = command_settings.clone();
                        tokio::spawn(async move {
                            if persist {
                                if let Some(settings) = &settings {
                                    let _ = settings.write_error.lock().expect("settings error lock").take();
                                }
                            }
                            let label = if persist {
                                format!("Default model: {}/{}", model.provider, model.id)
                            } else {
                                format!("Model: {}", model.id)
                            };
                            match agent
                                .set_model(model, ModelMutationOptions { persist })
                                .await
                            {
                                Ok(()) => {
                                    let error = if persist {
                                        settings.as_ref().and_then(|settings| {
                                            settings.write_error.lock().expect("settings error lock").take()
                                        })
                                    } else {
                                        None
                                    };
                                    let update = match error {
                                        Some(error) => Update::Refused(format!("Model selected, but settings could not be saved: {error}")),
                                        None => Update::Status(label),
                                    };
                                    let _ = sender.send(update);
                                }
                                Err(error) => {
                                    let _ = sender.send(Update::Refused(error.to_string()));
                                }
                            }
                        });
                    }
                    Command::RefreshModels(runtime, generation) => {
                        let sender = error_sender.clone();
                        let coordinator = Arc::clone(&refresh_coordinator);
                        tokio::spawn(async move {
                            let result = coordinator
                                .refresh(&runtime, &dpi_ai_core::CancelToken::new())
                                .await;
                            let _ = sender.send(Update::ModelsRefreshed(result, generation));
                        });
                    }
                    Command::Reload => {
                        let agent = agent.clone();
                        let sender = error_sender.clone();
                        let settings = command_settings.clone();
                        let resources = command_resources.clone();
                        tokio::spawn(async move {
                            if let Some(settings) = &settings {
                                let _ = settings.write_error.lock().expect("settings error lock").take();
                            }
                            if let Some(resources) = &resources {
                                let _ = resources.take_reload_error();
                            }
                            let result = agent.reload().await;
                            let error = settings.as_ref().and_then(|settings| settings.write_error.lock().expect("settings error lock").take())
                                .or_else(|| resources.as_ref().and_then(|resources| resources.take_reload_error()));
                            let update = match (result, error) {
                                (Err(error), _) => Update::Refused(error.to_string()),
                                (Ok(()), Some(error)) => Update::Refused(format!("Reload failed: {error}")),
                                (Ok(()), None) => match resources.as_ref() {
                                    Some(resources) => Update::Reloaded(
                                        resources.themes(),
                                        resources.theme_override().map(str::to_owned)
                                            .or_else(|| settings.as_ref().and_then(|settings| settings.theme())),
                                    ),
                                    None => Update::Status(
                                        crate::modes::interactive::commands::reload::RELOADED
                                            .to_owned(),
                                    ),
                                },
                            };
                            let _ = sender.send(update);
                        });
                    }
                    Command::NewSession => {
                        let result = match command_runtime.as_ref() {
                            Some(runtime) => match runtime.new_session(None).await {
                                Ok(outcome) if !outcome.cancelled() => {
                                    agent = runtime.session();
                                    // `/new` renders `Spacer(1)` + `ThemedText(..., 1, 1)` in accent,
                                    // not the dim status line `report_result` writes.
                                    let _ = error_sender.send(Update::Line(
                                        LineKind::Accent,
                                        slash::new::STARTED.to_owned(),
                                    ));
                                    Ok(None)
                                }
                                Ok(_) => Ok(None),
                                Err(error) => Err(slash::new::failed(&error.to_string())),
                            },
                            None => Err(no_session_runtime()),
                        };
                        report_result(result, &error_sender);
                    }
                    Command::CloneSession => {
                        let result = match command_runtime.as_ref() {
                            Some(runtime) => match agent.store().leaf_id() {
                                Some(leaf) => match runtime.fork(&leaf, ForkPosition::At).await {
                                    Ok(outcome) if !outcome.cancelled => {
                                        agent = runtime.session();
                                        Ok(Some(slash::clone::CLONED.to_owned()))
                                    }
                                    Ok(_) => Ok(None),
                                    Err(error) => Err(error.to_string()),
                                },
                                None => Ok(Some(slash::clone::NOTHING.to_owned())),
                            },
                            None => Err(no_session_runtime()),
                        };
                        report_result(result, &error_sender);
                    }
                    Command::ForkEntry(entry_id) => {
                        let result = match command_runtime.as_ref() {
                            Some(runtime) => {
                                match runtime.fork(&entry_id, ForkPosition::Before).await {
                                    Ok(outcome) if !outcome.cancelled => {
                                        agent = runtime.session();
                                        if let Some(text) = outcome.selected_text {
                                            let _ = error_sender.send(Update::EditorText(text));
                                        }
                                        Ok(Some(slash::fork::FORKED.to_owned()))
                                    }
                                    Ok(_) => Ok(None),
                                    Err(error) => Err(error.to_string()),
                                }
                            }
                            None => Err(no_session_runtime()),
                        };
                        report_result(result, &error_sender);
                    }
                    Command::ImportSession(path) => {
                        let result = match command_runtime.as_ref() {
                            Some(runtime) => match runtime.import_from_jsonl(&path, None).await {
                                Ok(outcome) if !outcome.cancelled() => {
                                    Ok(Some(slash::import::imported(&path)))
                                }
                                Ok(_) => Ok(Some(slash::import::CANCELLED.to_owned())),
                                Err(
                                    crate::core::agent_session_runtime::RuntimeError::ImportFileNotFound(
                                        error,
                                    ),
                                ) => Err(slash::import::failed(&error.message())),
                                Err(error) => Err(slash::import::failed(&error.to_string())),
                            },
                            None => Err(no_session_runtime()),
                        };
                        report_result(result, &error_sender);
                    }
                    Command::SwitchSession(path) => {
                        let result = match command_runtime.as_ref() {
                            Some(runtime) => match runtime.switch_session(&path, None).await {
                                Ok(outcome) if !outcome.cancelled() => {
                                    agent = runtime.session();
                                    Ok(Some(slash::resume::RESUMED.to_owned()))
                                }
                                Ok(_) => Ok(Some(slash::resume::CANCELLED.to_owned())),
                                // The original asks what to do when the stored cwd is gone: continue in
                                // the fallback directory, fork into it, or cancel. The port reports the
                                // error instead, because the three-way prompt is a UI flow that is not
                                // mounted here; nothing is guessed on the user's behalf.
                                Err(error) => Err(error.to_string()),
                            },
                            None => Err(no_session_runtime()),
                        };
                        report_result(result, &error_sender);
                    }
                    Command::SetScopedModels(enabled) => {
                        // `updateSessionModels`: the enabled ids become the running session's cycle list,
                        // and "all models" (or none) means no restriction. `enabledModels` is already
                        // persisted by the menu's own save.
                        let models = agent.dependencies().models.available_models();
                        agent.set_scoped_models(scoped_models_menu::session_models_for(
                            enabled.as_deref(),
                            &models,
                        ));
                        let _ = error_sender.send(Update::Refresh);
                    }
                    Command::ListCredentials => {
                        let result = match command_runtime.as_ref().map(|runtime| {
                            runtime.with_services(|services| Arc::clone(&services.model_runtime))
                        }) {
                            Some(runtime) => runtime
                                .list_credentials()
                                .await
                                .map_err(|error| error.message),
                            None => Err(no_session_runtime()),
                        };
                        let _ = error_sender.send(Update::LogoutProviders(result));
                    }
                    Command::LogoutProvider(provider_id) => {
                        let runtime = command_runtime.as_ref().map(|runtime| {
                            runtime.with_services(|services| Arc::clone(&services.model_runtime))
                        });
                        let result = match runtime {
                            Some(runtime) => {
                                let auth_type = if runtime.is_using_oauth(&provider_id) {
                                    AuthType::OAuth
                                } else {
                                    AuthType::ApiKey
                                };
                                let name = runtime
                                    .get_provider(&provider_id)
                                    .map_or_else(|| provider_id.clone(), |provider| provider.name.clone());
                                let row = AuthSelectorProvider {
                                    id: provider_id.clone(),
                                    name,
                                    auth_type,
                                    method_name: None,
                                    status: None,
                                    subscription: None,
                                };
                                match runtime
                                    .commit_credential(
                                        &provider_id,
                                        crate::core::model_runtime::CredentialOperation::Logout,
                                        None,
                                    )
                                    .await
                                {
                                    Ok(()) => Ok(Some(auth_menu::logout_succeeded(&row))),
                                    Err(error) => Err(format!(
                                        "Logout failed: {}",
                                        error.message()
                                    )),
                                }
                            }
                            None => Err(no_session_runtime()),
                        };
                        report_result(result, &error_sender);
                    }
                    Command::LoginProvider {
                        provider_id,
                        provider_name,
                        auth_type,
                        cancel,
                    } => {
                        let runtime = command_runtime.as_ref().map(|runtime| {
                            runtime.with_services(|services| Arc::clone(&services.model_runtime))
                        });
                        let updates = error_sender.clone();
                        // The device id is read before the flow is spawned: the settings store is not
                        // `Send`, and the id is plain text the flow needs once.
                        let device_id = settings_menu::device_id(
                            menu_settings(&agent, &command_agent_dir).as_ref(),
                        );
                        match runtime {
                            Some(runtime) => {
                                tokio::spawn(async move {
                                    let interaction = UiAuthInteraction {
                                        updates: updates.clone(),
                                        cancel,
                                    };
                                    let result = run_provider_login(
                                        &runtime,
                                        &provider_id,
                                        auth_type,
                                        &interaction,
                                        &device_id,
                                    )
                                    .await;
                                    let _ = updates.send(Update::AuthFinished {
                                        provider_id,
                                        provider_name,
                                        auth_type,
                                        result,
                                    });
                                });
                            }
                            None => {
                                let _ = updates.send(Update::AuthFinished {
                                    provider_id,
                                    provider_name,
                                    auth_type,
                                    result: Err(no_session_runtime()),
                                });
                            }
                        }
                    }
                    Command::BugSummary(hint) => {
                        let session = agent.clone();
                        let updates = error_sender.clone();
                        let stream = stream.clone();
                        tokio::spawn(async move {
                            let result = match stream.as_ref() {
                                Some(stream) => {
                                    generate_bug_report_summary(
                                        &session,
                                        stream.as_ref(),
                                        hint.as_deref(),
                                    )
                                    .await
                                }
                                None => Err(
                                    "this host has no transport for a bug report summary".to_owned()
                                ),
                            };
                            let _ = updates.send(Update::BugSummary(result));
                        });
                    }
                    Command::McpAction { server, action } => {
                        // The manager's action runs here because only this thread may await the
                        // host; the repaint that shows its result is `Update::Refresh`, which
                        // re-renders the mounted view from the host's new state.
                        let updates = error_sender.clone();
                        tokio::spawn(async move {
                            crate::extensions::mcp::index::run_manager_action(&server, &action).await;
                            let _ = updates.send(Update::Refresh);
                        });
                    }
                    Command::Quit => break,
                }
            }
        });
    });

    let footer_data = Arc::new(FooterDataProvider::new(session.store().cwd()));
    let footer = Rc::new(RefCell::new(SessionFooter::with_theme(
        session.clone(),
        Arc::clone(&footer_data),
        current_theme(),
    )));
    let mut viewport = ChatViewport::with_cwd(session.store().cwd());
    viewport.restore(&session.store().branch());
    // `getChangelogForDisplay` runs before the chat is drawn and records the version the moment the
    // entries are shown, so the block below is built from the setting as it was at startup.
    let changelog_components = app_settings.as_ref().map_or_else(Vec::new, |settings| {
        startup_changelog(settings, !viewport.entries().is_empty(), &header_theme)
    });
    for entry in viewport.entries() {
        if let crate::modes::interactive::chat_viewport::Entry::User(text) = entry {
            editor.borrow_mut().editor_mut().add_to_history(text);
        }
    }
    let editor_slot_component =
        crate::modes::interactive::components::extension_editor_slot::extension_editor_component(
            Rc::clone(&editor),
            extension_runtime.clone(),
        );
    let state = Rc::new(RefCell::new(State {
        tui: Rc::clone(&tui),
        layout,
        editor: Rc::clone(&editor),
        editor_slot: Rc::clone(&editor_slot_component),
        editor_theme,
        completion_session: session.clone(),
        completion_settings,
        footer,
        viewport,
        status: None,
        selector: None,
        model_selector: None,
        scoped_selector: None,
        scoped_generation: 0,
        sections: Vec::new(),
        header: header_components,
        resources: resource_components,
        changelog: changelog_components,
        notices: Vec::new(),
        startup_expanded: Rc::new(Cell::new(verbose)),
        bash_command: String::new(),
        bash_excluded: false,
        bash_cancel: None,
        bash: crate::modes::interactive::bash_mode::BashExecutionHost::new(
            current_theme(),
            output_pad,
        ),
        pending_selector: None,
        pending_share: false,
        pending_bug: None,
        bug_run: None,
        pending_bug_summary: None,
        keybindings: Rc::clone(&bindings),
        commands: commands.clone(),
        selector_generation: 0,
        needs_redraw: false,
        exit_requested: false,
        pending_login: None,
        pending_close: false,
        pending_auth_reply: None,
        pending_dialog_input: None,
        pending_login_cancel: None,
        auth_dialog: None,
        pending_prompt_choice: Rc::new(RefCell::new(None)),
        pending_prompt_options: Vec::new(),
        login_context: None,
        pending_logout: None,
        login_cancelled: false,
        managed_tool_status_started: false,
        managed_tool_status: Vec::new(),
        footer_leaf: None,
        updates: sender.clone(),
        subscription: None,
        extension_ui: ExtensionUi::default(),
        extension_applied: OneShot::default(),
        extensions: extension_runtime.clone(),
        pending_extension_dialog: None,
        working_indicator: None,
        working_options: None,
        retry_indicator: None,
        retry_tick_ms: 0,
        compaction_indicator: None,
        footer_data,
    }));
    let initial_session = state.borrow().completion_session.clone();
    state.borrow_mut().attach_events(&initial_session);
    let quit = Rc::new(Cell::new(false));
    let open_model = Rc::new(RefCell::new(None::<String>));
    let selected_model = Rc::new(RefCell::new(None::<Option<(Model, bool)>>));
    let open_thinking = Rc::new(Cell::new(false));
    let selected_thinking = Rc::new(RefCell::new(None::<Option<(ModelThinkingLevel, bool)>>));
    let open_tree = Rc::new(Cell::new(false));
    let selected_tree = Rc::new(RefCell::new(None::<Option<String>>));
    let summary_choice = Rc::new(RefCell::new(None::<Option<(String, bool)>>));
    let tree_label_error = Rc::new(RefCell::new(None::<String>));

    // A submit runs inside the TUI's own input borrow, so the closure must not ask the TUI for its
    // size or a render: doing that re-enters the terminal's `RefCell` and panics. The line is left
    // here and the loop, outside that borrow, turns it into a command.
    let pending_submit = Rc::new(RefCell::new(None::<String>));
    {
        let commands = commands.clone();
        let quit = Rc::clone(&quit);
        let pending_submit = Rc::clone(&pending_submit);
        editor.borrow_mut().editor_mut().on_submit = Some(Box::new(move |text: &str| {
            let text = text.trim();
            if text.is_empty() {
                return;
            }
            // `/quit` ends the loop on this thread: it is the one command whose effect is this thread's,
            // and a round trip through the agent would leave the UI running for a frame after the user
            // asked to leave.
            if text == "/quit" {
                quit.set(true);
                return;
            }
            *pending_submit.borrow_mut() = Some(text.to_owned());
            let _ = &commands;
        }));
    }

    let clear = Rc::new(Cell::new(false));
    let follow_up = Rc::new(Cell::new(false));
    let interrupt = Rc::new(Cell::new(false));
    let dequeue = Rc::new(Cell::new(false));
    let toggle_thinking = Rc::new(Cell::new(false));
    let toggle_tools = Rc::new(Cell::new(false));
    {
        let mut editor = editor.borrow_mut();
        let interrupt = Rc::clone(&interrupt);
        editor.on_escape = Some(Box::new(move || {
            interrupt.set(true);
        }));
        let exit = Rc::clone(&quit);
        editor.on_ctrl_d = Some(Box::new(move || exit.set(true)));
        let follow_up = Rc::clone(&follow_up);
        editor.on_action(
            "app.message.followUp",
            Box::new(move || follow_up.set(true)),
        );
        let dequeue = Rc::clone(&dequeue);
        editor.on_action("app.message.dequeue", Box::new(move || dequeue.set(true)));
        let open_model = Rc::clone(&open_model);
        editor.on_action(
            "app.model.select",
            Box::new(move || *open_model.borrow_mut() = Some(String::new())),
        );
        let open_tree = Rc::clone(&open_tree);
        editor.on_action("app.session.tree", Box::new(move || open_tree.set(true)));
        for (action, flag) in [
            ("app.thinking.toggle", Rc::clone(&toggle_thinking)),
            ("app.tools.expand", Rc::clone(&toggle_tools)),
        ] {
            editor.on_action(action, Box::new(move || flag.set(!flag.get())));
        }
        let sender = commands.clone();
        editor.on_action(
            "app.thinking.cycle",
            Box::new(move || {
                let _ = sender.send(Command::CycleThinking);
            }),
        );
        for (action, direction) in [
            ("app.model.cycleForward", CycleDirection::Forward),
            ("app.model.cycleBackward", CycleDirection::Backward),
        ] {
            let sender = commands.clone();
            editor.on_action(
                action,
                Box::new(move || {
                    let _ = sender.send(Command::CycleModel(direction));
                }),
            );
        }
        let clear = Rc::clone(&clear);
        let exit = Rc::clone(&quit);
        let mut last_clear: Option<std::time::Instant> = None;
        editor.on_action(
            "app.clear",
            Box::new(move || {
                let now = std::time::Instant::now();
                if last_clear.is_some_and(|last| now.duration_since(last).as_millis() < 500) {
                    exit.set(true);
                } else {
                    clear.set(true);
                    last_clear = Some(now);
                }
            }),
        );
    }

    state.borrow().redraw();
    // The editor slot, not the built-in editor: the layout mounts the slot, and a custom
    // `setEditorComponent` component owns the keystrokes once one is installed.
    let focus = Rc::clone(&state.borrow().editor_slot);
    tui.set_focus(Some(focus));
    tui.start();
    // The original mounts the TUI, then awaits fd and rg, and only then renders the initial messages and
    // enables the submit handlers. Blocking here is that await: the status lines land above the restored
    // transcript because they are added while it is not yet in the child list.
    let startup_statuses = ensure_managed_tools();
    if !startup_statuses.is_empty() {
        let mut started = state.borrow().managed_tool_status_started;
        let components = crate::modes::interactive::components::managed_tool_status::components(
            &startup_statuses,
            &mut started,
        );
        {
            let mut state = state.borrow_mut();
            state.managed_tool_status_started = started;
            state.viewport.push_notices_front(components);
            state.redraw();
        }
    }

    // The tmux keyboard probe: the original starts it right after the UI, and its warning lands in the
    // chat with the managed-tool statuses (a spare line, then one warning-coloured line with one cell
    // of padding, which is `showWarning`'s shape).
    if let Some(warning) = crate::modes::interactive::tmux_keyboard::probe() {
        let theme = current_theme();
        let mut state = state.borrow_mut();
        state.viewport.push_notice(
            Rc::new(RefCell::new(dpi_tui::components::basic::Spacer::new(1))) as SharedComponent,
        );
        state
            .viewport
            .push_notice(Rc::new(RefCell::new(dpi_tui::components::basic::Text::new(
                theme.fg("warning", &format!("Warning: {warning}")),
                1,
                0,
                None,
            ))) as SharedComponent);
        state.redraw();
    }

    // `checkForNewPiVersion` and `checkForPackageUpdates`: two background checks whose answers the UI
    // loop appends to the chat. They run in the original's order - pi first, packages second - so the
    // boxes keep their order, and neither can hold startup: a failing fetch, a refused status or an
    // offline run simply never sends an update.
    if let Some(settings) = app_settings.clone() {
        let updates = state.borrow().updates.clone();
        let cwd = session.store().cwd();
        let agent_dir = agent_dir.clone();
        std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                use crate::utils::version_check::{
                    LatestReleaseOptions, get_latest_dpi_release, is_newer_package_version,
                };
                if std::env::var_os("DPI_SKIP_VERSION_CHECK").is_none() {
                    let client = dpi_ai::http::ReqwestClient::new();
                    let version = crate::config::MIRRORED_VERSION;
                    if let Some(release) =
                        get_latest_dpi_release(&client, version, LatestReleaseOptions::default())
                            .await
                        && is_newer_package_version(&release.version, version)
                    {
                        let _ = updates.send(Update::VersionNotice(Box::new(release)));
                    }
                }
                let manager = crate::core::package_manager::DefaultPackageManager::new(
                    crate::core::package_manager::PackageManagerOptions {
                        command_output: crate::core::package_manager::PackageCommandOutput::Capture,
                        ..crate::core::package_manager::PackageManagerOptions::new(
                            cwd.clone(),
                            agent_dir.clone(),
                        )
                    },
                );
                let settings_manager = AppSettings::manager(
                    std::path::Path::new(&cwd),
                    std::path::Path::new(&agent_dir),
                    settings.is_project_trusted(),
                );
                let updates_found = manager.check_for_available_updates(&settings_manager).await;
                if !updates_found.is_empty() {
                    let _ = updates.send(Update::PackageNotices(
                        updates_found
                            .into_iter()
                            .map(|update| update.display_name)
                            .collect(),
                    ));
                }
            });
        });
    }

    // `session_start`: the event that tells an extension a session exists, and what everything it
    // does at startup hangs off - a goal widget, a status line, a tool it activates. The original
    // fires it with the interface already mounted, so a handler that asks a question can show it;
    // the dispatch therefore runs on its own thread, and the loop above answers the dialogs it
    // parks. Awaiting it before the loop existed is what made a startup question unanswerable.
    {
        let session = state.borrow().completion_session.clone();
        spawn_session_start(session);
    }
    let mut now_ms: u64 = 0;
    loop {
        let mut changed = tui.poll_terminal_input(now_ms);
        // Take the pending selector before borrowing anything: a `RefMut` held through the body
        // would still own the state when `open_selector` borrows it again.
        let pending_selector = state.borrow_mut().pending_selector.take();
        if let Some(selector) = pending_selector {
            match selector {
                Selector::Model { search } => {
                    *open_model.borrow_mut() = Some(search.unwrap_or_default());
                }
                Selector::Thinking => open_thinking.set(true),
                Selector::Tree => open_tree.set(true),
                other => open_selector(
                    &state,
                    other,
                    &tui,
                    &commands,
                    session_slot.as_ref(),
                    model_runtime.as_ref(),
                    &ui_agent_dir,
                ),
            }
            changed = true;
        }
        let pending_login = state.borrow_mut().pending_login.take();
        if let Some((step, context)) = pending_login {
            mount_login_step(&state, step, context, &commands);
            changed = true;
        }
        if state.borrow_mut().pending_close {
            state.borrow_mut().pending_close = false;
            state.borrow_mut().close_selector();
            changed = true;
        }
        if state.borrow().needs_redraw {
            state.borrow_mut().needs_redraw = false;
            state.borrow().redraw();
            changed = true;
        }
        let pending_logout = state.borrow_mut().pending_logout.take();
        if let Some(result) = pending_logout {
            match result {
                // Both lines are transcript notices in the original (`showInfo`), not the status
                // strip above the composer: they scroll with the conversation and appear where the
                // turn left off.
                // `showError` for an unreadable credential file; `showStatus` (the dim transcript
                // line, which replaces itself if another status follows) for "nothing to remove".
                // Neither is the status strip above the composer.
                Err(message) => {
                    let mut state = state.borrow_mut();
                    state.viewport.push_error(format!(
                        "Error: {}",
                        auth_menu::credentials_unreadable(&message)
                    ));
                    state.redraw();
                }
                Ok(credentials) if credentials.is_empty() => {
                    let mut state = state.borrow_mut();
                    state
                        .viewport
                        .push_extension_status(auth_menu::no_stored_credentials());
                    state.redraw();
                }
                Ok(credentials) => {
                    let providers = model_runtime
                        .as_ref()
                        .map_or_else(Vec::new, |runtime| runtime.get_providers());
                    let options = auth_menu::logout_options(credentials, &providers);
                    let weak = Rc::downgrade(&state);
                    let logout_commands = commands.clone();
                    let select_weak = weak.clone();
                    let selector = OAuthSelectorComponent::new(
                        AuthSelectorMode::Logout,
                        options,
                        Box::new(move |provider_id, _| {
                            let _ = logout_commands
                                .send(Command::LogoutProvider(provider_id.to_owned()));
                            close_mounted(&select_weak);
                        }),
                        Box::new(move || close_mounted(&weak)),
                        None,
                    );
                    mount_component(&state, Rc::new(RefCell::new(selector)) as SharedComponent);
                }
            }
            changed = true;
        }
        let prompt_choice = state.borrow().pending_prompt_choice.borrow_mut().take();
        if let Some(label) = prompt_choice {
            let options = std::mem::take(&mut state.borrow_mut().pending_prompt_options);
            let reply = state.borrow_mut().pending_auth_reply.take();
            if let Some(reply) = reply {
                let answer = if label.is_empty() {
                    Err(auth_menu::LOGIN_CANCELLED.to_owned())
                } else {
                    options
                        .iter()
                        .find(|option| option.label == label)
                        .map_or_else(
                            || Err(auth_menu::LOGIN_CANCELLED.to_owned()),
                            |option| Ok(option.id.clone()),
                        )
                };
                let _ = reply.send(answer);
            }
            // The selector replaced the dialog; the original's `restoreDialog` puts it back.
            state.borrow_mut().restore_auth_dialog();
            changed = true;
        }
        let dialog_input = state.borrow_mut().pending_dialog_input.take();
        if let Some(mut input) = dialog_input {
            match input.try_recv() {
                Ok(answer) => {
                    let reply = state.borrow_mut().pending_auth_reply.take();
                    if let Some(reply) = reply {
                        let _ = reply.send(answer);
                    }
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    state.borrow_mut().pending_dialog_input = Some(input);
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {}
            }
            changed = true;
        }
        if state.borrow_mut().login_cancelled {
            state.borrow_mut().login_cancelled = false;
            let token = state.borrow_mut().pending_login_cancel.take();
            if let Some(token) = token {
                token.cancel();
            }
            let reply = state.borrow_mut().pending_auth_reply.take();
            if let Some(reply) = reply {
                let _ = reply.send(Err(auth_menu::LOGIN_CANCELLED.to_owned()));
            }
            state.borrow_mut().pending_dialog_input = None;
            // The original restores the editor and reopens the menu the login started from; the flow's
            // own error path already leaves the selector unmounted, so the next step is the menu.
            state.borrow_mut().auth_dialog = None;
            let login_context = state.borrow_mut().login_context.take();
            let next = login_context.map(|context| {
                (
                    auth_menu::auth_type_step(&context.all, context.scoped.as_deref()),
                    LoginContext {
                        from_auth_type: false,
                        ..context
                    },
                )
            });
            if next.is_some() {
                state.borrow_mut().pending_login = next;
            } else {
                state.borrow_mut().pending_close = true;
            }
            changed = true;
        }
        if open_tree.replace(false) {
            let manager = session_slot
                .as_ref()
                .and_then(|slot| slot.manager())
                .or_else(|| app_store.as_ref().map(|store| Arc::clone(&store.0)));
            if let Some(manager) = manager {
                let tree = manager.tree();
                if tree.is_empty() {
                    state.borrow_mut().status = Some("No entries in session".to_owned());
                    state.borrow().redraw();
                } else {
                    let on_select = Rc::clone(&selected_tree);
                    let on_cancel = Rc::clone(&selected_tree);
                    let label_manager = Arc::clone(&manager);
                    let label_error = Rc::clone(&tree_label_error);
                    let leaf_id = state.borrow().completion_session.store().leaf_id();
                    let selector = Rc::new(RefCell::new(TreeSelectorComponent::new(
                        &tree,
                        leaf_id.as_deref(),
                        tui.rows(),
                        Box::new(move |id| *on_select.borrow_mut() = Some(Some(id.to_owned()))),
                        Box::new(move || *on_cancel.borrow_mut() = Some(None)),
                        Some(Box::new(move |id, label| {
                            if let Err(error) = label_manager.append_label_change(id, label) {
                                *label_error.borrow_mut() = Some(error);
                            }
                        })),
                        None,
                        None,
                        None,
                    )));
                    let selector: SharedComponent = selector;
                    state.borrow_mut().selector = Some(Rc::clone(&selector));
                    state.borrow().redraw();
                    tui.set_focus(Some(selector));
                }
            } else {
                state.borrow_mut().status = Some("Session tree is unavailable".to_owned());
                state.borrow().redraw();
            }
            changed = true;
        }
        if let Some(error) = tree_label_error.borrow_mut().take() {
            state.borrow_mut().status = Some(format!("Label error: {error}"));
            changed = true;
        }
        if let Some(selection) = selected_tree.borrow_mut().take() {
            state.borrow_mut().selector = None;
            let session = state.borrow().completion_session.clone();
            if let Some(id) = selection {
                if session.store().leaf_id().as_deref() == Some(id.as_str()) {
                    state.borrow_mut().status = Some("Already at this point".to_owned());
                } else if session.settings().branch_summary_settings().skip_prompt {
                    let _ = commands.send(Command::NavigateTree(id, false));
                } else {
                    let on_select = Rc::clone(&summary_choice);
                    let on_cancel = Rc::clone(&summary_choice);
                    let target = id.clone();
                    let selector = Rc::new(RefCell::new(ExtensionSelectorComponent::new(
                        "Summarize branch?",
                        vec!["No summary".to_owned(), "Summarize".to_owned()],
                        Box::new(move |choice| {
                            *on_select.borrow_mut() =
                                Some(Some((target.clone(), choice == "Summarize")))
                        }),
                        Box::new(move || *on_cancel.borrow_mut() = Some(None)),
                        ExtensionSelectorOptions::default(),
                    )));
                    let selector: SharedComponent = selector;
                    state.borrow_mut().selector = Some(Rc::clone(&selector));
                    state.borrow().redraw();
                    tui.set_focus(Some(selector));
                    changed = true;
                    continue;
                }
            }
            state.borrow().redraw();
            let focus = Rc::clone(&state.borrow().editor_slot);
            tui.set_focus(Some(focus));
            changed = true;
        }
        if let Some(selection) = summary_choice.borrow_mut().take() {
            state.borrow_mut().selector = None;
            state.borrow().redraw();
            let focus = Rc::clone(&state.borrow().editor_slot);
            tui.set_focus(Some(focus));
            if let Some((id, summarize)) = selection {
                let _ = commands.send(Command::NavigateTree(id, summarize));
            } else {
                open_tree.set(true);
            }
            changed = true;
        }
        if open_thinking.replace(false) {
            let session = state.borrow().completion_session.clone();
            let on_select = Rc::clone(&selected_thinking);
            let on_save = Rc::clone(&selected_thinking);
            let on_cancel = Rc::clone(&selected_thinking);
            let selector = Rc::new(RefCell::new(ThinkingSelectorComponent::new(
                session.thinking_level(),
                &session.available_thinking_levels(),
                Box::new(move |level| *on_select.borrow_mut() = Some(Some((level, false)))),
                Box::new(move || *on_cancel.borrow_mut() = Some(None)),
                Some(Box::new(move |level| {
                    *on_save.borrow_mut() = Some(Some((level, true)))
                })),
                session.settings().default_thinking_level(),
            )));
            let component = Rc::clone(&selector) as SharedComponent;
            state.borrow_mut().selector = Some(Rc::clone(&component));
            state.borrow().redraw();
            tui.set_focus(Some(component));
            changed = true;
        }
        if let Some(selection) = selected_thinking.borrow_mut().take() {
            state.borrow_mut().selector = None;
            state.borrow().redraw();
            let focus = Rc::clone(&state.borrow().editor_slot);
            tui.set_focus(Some(focus));
            if let Some((level, persist)) = selection {
                let _ = commands.send(Command::SelectThinking(
                    dpi_ai::models::thinking_level_name(level).to_owned(),
                    persist,
                ));
            }
            changed = true;
        }
        if let Some(search) = open_model.borrow_mut().take() {
            let session = state.borrow().completion_session.clone();
            if let Some(runtime) = &model_runtime {
                let on_select = Rc::clone(&selected_model);
                let on_save = Rc::clone(&selected_model);
                let on_cancel = Rc::clone(&selected_model);
                let selector = Rc::new(RefCell::new(ModelSelectorComponent::new(
                    Some(tui.render_handle()),
                    session.model(),
                    Arc::clone(runtime),
                    session.scoped_models().to_vec(),
                    ModelSelectorCallbacks {
                        on_select: Box::new(move |model| {
                            *on_select.borrow_mut() = Some(Some((model.clone(), false)))
                        }),
                        on_select_as_default: Some(Box::new(move |model| {
                            *on_save.borrow_mut() = Some(Some((model.clone(), true)))
                        })),
                        on_cancel: Box::new(move || *on_cancel.borrow_mut() = Some(None)),
                    },
                    Some(&search),
                    None,
                )));
                let generation = {
                    let mut state = state.borrow_mut();
                    state.selector_generation += 1;
                    state.selector = Some(Rc::clone(&selector) as SharedComponent);
                    state.model_selector = Some(Rc::clone(&selector));
                    state.selector_generation
                };
                state.borrow().redraw();
                tui.set_focus(Some(selector as SharedComponent));
                let _ = commands.send(Command::RefreshModels(Arc::clone(runtime), generation));
            } else {
                state.borrow_mut().status =
                    Some("Model selector is unavailable for this session".to_owned());
                state.borrow().redraw();
            }
            changed = true;
        }
        if let Some(selection) = selected_model.borrow_mut().take() {
            state.borrow_mut().selector = None;
            state.borrow().redraw();
            let focus = Rc::clone(&state.borrow().editor_slot);
            tui.set_focus(Some(focus));
            if let Some((model, persist)) = selection {
                let _ = commands.send(Command::SelectModel(model, persist));
            }
            changed = true;
        }
        if clear.replace(false) {
            editor.borrow_mut().editor_mut().set_text("");
            changed = true;
        }
        if state.borrow_mut().pending_share {
            state.borrow_mut().pending_share = false;
            let manager = session_slot
                .as_ref()
                .and_then(|slot| slot.manager())
                .or_else(|| app_store.as_ref().map(|store| Arc::clone(&store.0)));
            run_share(
                &state,
                manager.as_ref(),
                app_settings.as_deref(),
                model_runtime.as_ref(),
            );
            changed = true;
        }
        let pending_bug = state.borrow_mut().pending_bug.take();
        if let Some(hint) = pending_bug {
            let manager = session_slot
                .as_ref()
                .and_then(|slot| slot.manager())
                .or_else(|| app_store.as_ref().map(|store| Arc::clone(&store.0)));
            let extensions = app_resources.as_ref().map_or_else(Vec::new, |resources| {
                extension_descriptions(resources, &session_cwd, &agent_dir)
            });
            let extension_errors = extension_runtime.as_ref().map_or_else(Vec::new, |runtime| {
                runtime
                    .load_errors()
                    .iter()
                    .map(|error| (error.path.clone(), error.error.clone()))
                    .collect()
            });
            start_bug(
                &state,
                manager.as_ref(),
                app_settings.as_deref(),
                model_runtime.as_ref(),
                extensions,
                extension_errors,
                hint,
            );
            changed = true;
        }
        let bug_summary = state.borrow_mut().pending_bug_summary.take();
        if let Some(result) = bug_summary {
            let run = state.borrow_mut().bug_run.take();
            if let Some(run) = run {
                let host =
                    Rc::new(RefCell::new(FlowHost::new(&state))) as Rc<RefCell<dyn BugReportHost>>;
                resume_summary(run, host, result);
            }
            changed = true;
        }
        let current_session = state.borrow().completion_session.clone();
        let escape = interrupt.replace(false);
        // Escape aborts a running `!` command when no turn is streaming, which is the original's
        // `isBashRunning -> abortBash()` branch.
        if escape && !current_session.is_streaming() {
            if let Some(cancel) = state.borrow().bash_cancel.as_ref() {
                cancel.cancel();
            }
        }
        // Escape during a retry wait cancels the wait alone, which is what the retry indicator
        // offers; during a turn it aborts the turn.
        let retrying = state.borrow().retry_indicator.is_some();
        let compacting = state.borrow().compaction_indicator.is_some();
        let interrupted = escape && (current_session.is_streaming() || retrying || compacting);
        let dequeued = dequeue.replace(false);
        if interrupted || dequeued {
            let (steering, follow_up) = current_session.clear_queue();
            let count = steering.len() + follow_up.len();
            if count > 0 {
                let mut editor = editor.borrow_mut();
                let current = editor.editor().get_expanded_text();
                let text = restored_queue_text(steering, follow_up, &current);
                editor.editor_mut().set_text(&text);
            }
            if escape && retrying {
                let _ = commands.send(Command::AbortRetry);
            } else if escape && compacting {
                let _ = commands.send(Command::AbortCompaction);
            } else if interrupted {
                let _ = commands.send(Command::Abort);
            } else {
                state.borrow_mut().status = Some(if count == 0 {
                    "No queued messages to restore".to_owned()
                } else {
                    format!(
                        "Restored {count} queued message{} to editor",
                        if count == 1 { "" } else { "s" }
                    )
                });
                state.borrow().redraw();
            }
            changed = true;
        }
        if follow_up.replace(false) {
            let mut editor = editor.borrow_mut();
            let text = editor.editor().get_expanded_text();
            let text = text.trim();
            if !text.is_empty() {
                editor.editor_mut().add_to_history(text);
                editor.editor_mut().set_text("");
                let _ = commands.send(Command::Prompt(
                    text.to_owned(),
                    Some(crate::core::agent_session::config::StreamingBehavior::FollowUp),
                ));
                changed = true;
            }
        }
        if toggle_thinking.replace(false) {
            state.borrow_mut().viewport.toggle_thinking();
            state.borrow().redraw();
            changed = true;
        }
        if toggle_tools.replace(false) {
            // The same key expands the header and the loaded-resource listing, which is the
            // original's `toolOutputExpanded` driving every `ExpandableText` at once.
            let next = !state.borrow().startup_expanded.get();
            state.borrow_mut().set_startup_expanded(next);
            state.borrow_mut().viewport.toggle_tools();
            // `showStatus(\`Tool output: ${expanded ? "expanded" : "collapsed"}\`)`: a dim line with a
            // blank line above it, replacing the previous status when nothing else was added in
            // between - the same shape every other status line takes.
            state.borrow_mut().viewport.push_extension_status(format!(
                "Tool output: {}",
                if next { "expanded" } else { "collapsed" }
            ));
            state.borrow().redraw();
            changed = true;
        }
        if let Some(text) = pending_submit.borrow_mut().take() {
            let columns = tui.columns();
            let rows = tui.rows();
            // `/debug` records the screen, which only this thread can render; the rest of the line is
            // the command layer's to interpret.
            let screen = tui.render(columns);
            let _ = commands.send(Command::Submit {
                text,
                columns,
                rows,
                screen,
            });
        }
        changed |= state.borrow_mut().drain(&updates);
        // The borrow ends before the mount: `mount_component` takes the state again.
        let pending_dialog = state.borrow_mut().pending_extension_dialog.take();
        if let Some(dialog) = pending_dialog {
            mount_extension_dialog(&state, dialog);
            changed = true;
        }
        // The extensions' `ctx.ui` table is set from their own threads; reading it here is what turns
        // a widget or a status line into a frame.
        changed |= sync_extension_ui(&state, now_ms);
        // The session appends the assistant message without an `EntryAppended` event, so the footer's
        // context figure would keep the estimate it held while streaming. A leaf change is that append,
        // and it is the point the original recomputes the figure at.
        let leaf = state.borrow().completion_session.store().leaf_id();
        if state.borrow().footer_leaf != leaf {
            let mut state = state.borrow_mut();
            state.footer_leaf = leaf;
            state.footer.borrow_mut().refresh();
            state.footer.borrow_mut().invalidate();
            changed = true;
        }
        // A running command's loader advances here: the component owns no timer, and the loop is the
        // only place that knows a frame is due.
        if state.borrow_mut().bash.tick(now_ms) {
            changed = true;
            state.borrow().redraw();
        }
        if changed {
            tui.request_render(false);
        }
        tui.run_due_work();
        if quit.get() || state.borrow().exit_requested || tui.is_stopped() {
            break;
        }
        now_ms = now_ms.wrapping_add(4);
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    // `stopInteractiveTui`: with `fullscreenExitOutput: "transcript"` the original switches to the
    // regular renderer and prints the document; with `"resume-hint"` it leaves the alternate screen
    // without touching it. The alternate screen's stop is the same two shapes.
    let exit_output = settings_menu::fullscreen_exit_output(
        menu_settings(&state.borrow().completion_session, &agent_dir).as_ref(),
    );
    // `stopInteractiveTui`: a fullscreen renderer exiting with `transcript` first becomes a regular
    // one, prints the document to the main screen and only then stops. The terminal belongs to the
    // fullscreen renderer here, so the document is rendered from the same children and written
    // after the alternate screen is torn down - the frames are the same, and the transcript ends up
    // in the scrollback the way the original leaves it.
    let print_transcript =
        exit_output == FullscreenExitOutput::Transcript && tui.mode() == RendererMode::Fullscreen;
    if print_transcript {
        // The alternate screen reprints whatever the layout root renders when it stops unpreserved,
        // so the mode switch is a root swap: the regular renderer's document, in its own order.
        let mut children = state.borrow().document_mount_children();
        // The main screen leaves one newline after the document when it stops; the alternate screen's
        // reprint does not, so the document carries that line itself.
        children.push(spacer(1));
        tui.set_layout_root(Some(
            Rc::new(RefCell::new(dpi_tui::components::basic::VStack::new(
                children, 0,
            ))) as SharedComponent,
        ));
    }
    tui.stop(StopOptions {
        preserve_screen: exit_preserves_screen(tui.mode(), exit_output),
    });
    // The original prints the command that brings the session back on an interactive exit (`quit()`
    // disposes the runtime, which settles the run and flushes the file, and only then formats the
    // resume command), and skips it for a signal exit; every `break` above is the interactive path.
    // The agent thread still owns unprocessed submits here, and formatting before it finishes is
    // what left the hint blank while the session file was not flushed yet: quit first, then format.
    let _ = commands.send(Command::Quit);
    let _ = agent_thread.join();
    drop(state);
    if let Some(manager) = session_slot.as_ref().and_then(|slot| slot.manager()) {
        let resume = slash::resume::format_resume_command(
            manager.is_persisted(),
            manager.session_file().as_deref(),
            &manager.session_dir(),
            manager.uses_default_session_dir(&agent_dir),
            &manager.session_id(),
            std::io::stdout().is_terminal(),
        );
        if let Some(command) = resume {
            use std::io::Write;
            let theme = current_theme();
            let mut stdout = std::io::stdout();
            let _ = writeln!(stdout, "{}", theme.fg("dim", "To resume this session:"));
            let _ = writeln!(stdout, "{command}");
            let _ = stdout.flush();
        }
    }
    Ok(())
}

/// Emits `session_start` for `session` on its own thread.
///
/// The original fires the event with the interface already mounted, so a handler that asks a question
/// can show it; awaiting it on the UI thread would deadlock such a handler. The loop answers the
/// dialogs the handler parks.
fn spawn_session_start(session: AgentSession) {
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(dispatch_session_start(&session));
    });
}

/// Emits `session_start`, reports unhandled MCP servers, and offers resource paths.
///
/// The same three steps the print host performs; kept here rather than shared because the print
/// host's copy is private and this one runs on the interactive host's runtime.
async fn dispatch_session_start(session: &AgentSession) {
    let extensions = Arc::clone(session.extensions());
    let host = session.extension_host();
    let dependencies = session.dependencies();
    let event = crate::extensions::ExtensionEvent::SessionStart {
        reason: dependencies.session_start_reason,
        previous_session_file: dependencies.previous_session_file.clone(),
    };
    if let Err(errors) = extensions.emit(&event, &host).await {
        for error in errors {
            extensions.report_error(error);
        }
    }
    extensions.report_unhandled_mcp_servers();
    if extensions.has_handlers("resources_discover") {
        let reason = if matches!(
            dependencies.session_start_reason,
            crate::extensions::SessionStartReason::Reload
        ) {
            crate::extensions::DiscoverReason::Reload
        } else {
            crate::extensions::DiscoverReason::Startup
        };
        let offered = extensions
            .emit_resources_discover(&dependencies.cwd, reason.as_str(), &host)
            .await;
        // The original applies the offered paths to its loader, so a skill an extension discovers is
        // in the very next prompt. The session keeps them as an overlay on its resource provider.
        let skills: Vec<String> = offered
            .skill_paths
            .iter()
            .map(|path| path.path.clone())
            .collect();
        let prompts: Vec<String> = offered
            .prompt_paths
            .iter()
            .map(|path| path.path.clone())
            .collect();
        session.core().apply_discovered_resources(&skills, &prompts);
    }
}

/// A one-line error screen for a startup failure on a terminal. No session, no agent, no transport.
fn run_startup_error(message: &str) {
    let tui = TuiMainScreen::main_screen(Box::new(ProcessTerminal::new()));
    let editor = Rc::new(RefCell::new(Editor::new(
        EditorTheme::default(),
        EditorOptions::default(),
    )));
    let quit = Rc::new(Cell::new(false));
    {
        let quit = Rc::clone(&quit);
        editor.borrow_mut().on_submit = Some(Box::new(move |_| quit.set(true)));
    }
    let mut viewport = ChatViewport::new();
    viewport.push_info(format!("error: {message}"));
    viewport.push_info("press Enter to exit");
    {
        let base = tui.borrow();
        for child in viewport.children() {
            base.add_child(child);
        }
        base.add_child(Rc::clone(&editor) as SharedComponent);
    }
    tui.borrow()
        .set_focus(Some(Rc::clone(&editor) as SharedComponent));
    TuiMainScreen::start(&tui);
    let mut now_ms = 0;
    loop {
        tui.borrow().poll_terminal_input(now_ms);
        tui.borrow().run_due_work();
        if quit.get() || tui.borrow().is_stopped() {
            break;
        }
        now_ms = now_ms.wrapping_add(4);
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    tui.borrow().stop(Default::default());
}

/// Restores queued messages before any text already in the editor.
fn restored_queue_text(steering: Vec<String>, follow_up: Vec<String>, current: &str) -> String {
    steering
        .into_iter()
        .chain(follow_up)
        .chain(std::iter::once(current.to_owned()))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The interactive driver over a virtual terminal, for the tests that prove `/share` and `/bug` are
/// mounted.
///
/// A test seam, not a second host: it builds the same [`State`] `run_with` builds, over a
/// [`dpi_tui::terminal::VirtualTerminal`] instead of the process terminal, and leaves out the
/// collaborators the two flows do not need. Input and rendering go through the TUI's own dispatch, so
/// a test drives the dialogs exactly as a user's keys do.
#[doc(hidden)]
pub struct TestDriver {
    state: Rc<RefCell<State>>,
    tui: Rc<RefCell<TuiMainScreen>>,
    settings: Arc<AppSettings>,
    updates: std::sync::mpsc::Receiver<Update>,
    commands: tokio::sync::mpsc::UnboundedReceiver<Command>,
}

impl TestDriver {
    /// Builds a driver over `session`, with `settings_json` written to `agent_dir`'s settings file.
    #[must_use]
    pub fn new(session: AgentSession, agent_dir: &str, settings_json: Option<&str>) -> Self {
        if let Some(json) = settings_json {
            let _ = std::fs::create_dir_all(agent_dir);
            let _ = std::fs::write(Path::new(agent_dir).join("settings.json"), json);
        }
        let cwd = session.store().cwd();
        let settings = AppSettings::shared(Path::new(&cwd), Path::new(agent_dir), true);
        let tui =
            TuiMainScreen::main_screen(Box::new(dpi_tui::terminal::VirtualTerminal::new(80, 24)));
        let platform = match std::env::consts::OS {
            "macos" => NodePlatform::Darwin,
            "linux" => NodePlatform::Linux,
            "windows" => NodePlatform::Win32,
            _ => NodePlatform::Other,
        };
        let env = std::env::vars().collect();
        let bindings = Rc::new(RefCell::new(KeybindingsManager::create(
            platform, &env, agent_dir,
        )));
        dpi_tui::keybindings::set_keybindings(Rc::new(
            dpi_tui::keybindings::KeybindingsManager::new(
                keybindings(platform, &env),
                bindings.borrow().get_user_bindings(),
            ),
        ));
        let editor_theme = Rc::new(RefCell::new(current_theme()));
        let editor = Rc::new(RefCell::new(CustomEditor::new(
            live_editor_theme(Rc::clone(&editor_theme)),
            Rc::clone(&bindings),
            CustomEditorOptions::default(),
        )));
        editor
            .borrow_mut()
            .editor_mut()
            .set_render_handle(Some(TuiMainScreen::render_handle(&tui)));
        let (commands, command_receiver) = tokio::sync::mpsc::unbounded_channel::<Command>();
        let (sender, updates) = std::sync::mpsc::channel::<Update>();
        let footer_data = Arc::new(FooterDataProvider::new(cwd.clone()));
        let footer = Rc::new(RefCell::new(SessionFooter::with_theme(
            session.clone(),
            Arc::clone(&footer_data),
            current_theme(),
        )));
        let mut viewport = ChatViewport::with_cwd(cwd);
        viewport.restore(&session.store().branch());
        let state = Rc::new(RefCell::new(State {
            tui: Rc::new(Renderer::Regular(Rc::clone(&tui))),
            layout: None,
            editor: Rc::clone(&editor),
            // The test driver mounts no extension runtime: the slot draws the built-in editor,
            // which is what the `/share` and `/bug` tests exercise.
            editor_slot: crate::modes::interactive::components::extension_editor_slot::extension_editor_component(
                Rc::clone(&editor),
                None,
            ),
            editor_theme,
            completion_session: session,
            completion_settings: Some(Arc::clone(&settings)),
            footer,
            viewport,
            status: None,
            selector: None,
            model_selector: None,
            sections: Vec::new(),
            header: Vec::new(),
            resources: Vec::new(),
            changelog: Vec::new(),
            notices: Vec::new(),
            startup_expanded: Rc::new(Cell::new(false)),
            bash: crate::modes::interactive::bash_mode::BashExecutionHost::new(current_theme(), 1),
            bash_command: String::new(),
            bash_excluded: false,
            bash_cancel: None,
            pending_selector: None,
            pending_share: false,
            pending_bug: None,
            bug_run: None,
            pending_bug_summary: None,
            keybindings: bindings,
            commands: commands.clone(),
            selector_generation: 0,
            scoped_selector: None,
            scoped_generation: 0,
            needs_redraw: false,
            exit_requested: false,
            pending_login: None,
            pending_close: false,
            pending_auth_reply: None,
            pending_dialog_input: None,
            pending_login_cancel: None,
            auth_dialog: None,
            pending_prompt_choice: Rc::new(RefCell::new(None)),
            pending_prompt_options: Vec::new(),
            login_context: None,
            pending_logout: None,
            login_cancelled: false,
            managed_tool_status_started: false,
            managed_tool_status: Vec::new(),
            footer_leaf: None,
            updates: sender,
            subscription: None,
            extension_ui: ExtensionUi::default(),
            extension_applied: OneShot::default(),
            extensions: None,
            pending_extension_dialog: None,
            working_indicator: None,
            working_options: None,
            retry_indicator: None,
            retry_tick_ms: 0,
            compaction_indicator: None,
            footer_data,
        }));
        state.borrow().redraw();
        // The state's own editor slot: the layout mounts that, so it is what holds focus.
        let focus = Rc::clone(&state.borrow().editor_slot);
        tui.borrow().set_focus(Some(focus));
        Self {
            state,
            tui,
            settings,
            updates,
            commands: command_receiver,
        }
    }

    /// Runs `/share` exactly as the loop's `pending_share` site does.
    pub fn run_share(&self, manager: &Arc<SessionManager>) {
        run_share(&self.state, Some(manager), Some(&self.settings), None);
    }

    /// Starts `/bug` exactly as the loop's `pending_bug` site does.
    pub fn start_bug(&self, manager: &Arc<SessionManager>, hint: Option<&str>) {
        start_bug(
            &self.state,
            Some(manager),
            Some(&self.settings),
            None,
            Vec::new(),
            Vec::new(),
            hint.map(str::to_owned),
        );
    }

    /// Sends one terminal key sequence through the TUI's own dispatch.
    pub fn handle_input(&self, data: &str) {
        self.tui.borrow().handle_input(data);
    }

    /// Applies a `ctx.ui` projection the way the loop's poll does.
    ///
    /// The statuses go to the footer's data provider, exactly as `sync_extension_ui` writes them, so
    /// a test sees the line the footer draws rather than a parallel copy.
    pub fn set_extension_ui(&self, ui: ExtensionUi) {
        {
            let mut state = self.state.borrow_mut();
            let previous = std::mem::replace(&mut state.extension_ui, ui);
            for (key, _) in &previous.statuses {
                state.footer_data.set_extension_status(key, None);
            }
            for (key, text) in &state.extension_ui.statuses {
                state.footer_data.set_extension_status(key, Some(text));
            }
            state.footer.borrow_mut().invalidate();
            state.footer.borrow_mut().refresh();
        }
        self.state.borrow().redraw();
    }

    /// Mounts one `ctx.ui` question as the loop does, answering on the returned channel.
    pub fn mount_dialog(&self, kind: &str, request: &str) -> std::sync::mpsc::Receiver<String> {
        let (reply, answer) = std::sync::mpsc::channel();
        mount_extension_dialog(
            &self.state,
            ExtensionDialog {
                kind: kind.to_owned(),
                request: serde_json::from_str(request).unwrap_or(dpi_ai_core::JsonValue::Null),
                reply,
            },
        );
        answer
    }

    /// The screen as the TUI would draw it.
    #[must_use]
    pub fn render(&self, width: usize) -> String {
        self.tui.borrow().render(width).join("\n")
    }

    /// Whether the editor, rather than a flow's dialog, has focus.
    ///
    /// The layout mounts the *slot* (`State::editor_slot`), not the inner `CustomEditor`: the slot is
    /// what forwards keystrokes to an extension's component when one is installed. Focus is therefore
    /// asked of the slot, which is also the component `close_selector` refocuses.
    #[must_use]
    pub fn editor_focused(&self) -> bool {
        let editor = Rc::clone(&self.state.borrow().editor_slot);
        self.tui
            .borrow()
            .get_focused_component()
            .is_some_and(|focused| Rc::ptr_eq(&focused, &editor))
    }

    /// Whether a flow has a dialog mounted in the editor's place.
    #[must_use]
    pub fn selector_mounted(&self) -> bool {
        self.state.borrow().selector.is_some()
    }

    /// The hint of the `/bug` summary request the flow sent, if it sent one.
    pub fn bug_summary_hint(&mut self) -> Option<Option<String>> {
        while let Ok(command) = self.commands.try_recv() {
            if let Command::BugSummary(hint) = command {
                return Some(hint);
            }
        }
        None
    }

    /// Delivers a summary answer the way the agent thread does, then drains it and resumes the flow.
    pub fn deliver_bug_summary(&mut self, result: Result<String, String>) {
        let _ = self.state.borrow().updates.send(Update::BugSummary(result));
        {
            let mut state = self.state.borrow_mut();
            state.drain(&self.updates);
        }
        let pending = self.state.borrow_mut().pending_bug_summary.take();
        if let Some(result) = pending {
            let run = self.state.borrow_mut().bug_run.take();
            if let Some(run) = run {
                let host = Rc::new(RefCell::new(FlowHost::new(&self.state)))
                    as Rc<RefCell<dyn BugReportHost>>;
                resume_summary(run, host, result);
            }
        }
    }
}

#[cfg(test)]
mod autocomplete_source_tests {
    use super::*;
    use crate::core::source_info::{SourceInfo, SourceOrigin, SourceScope};

    fn info(source: &str, scope: SourceScope) -> SourceInfo {
        SourceInfo {
            path: "/p/extension.ts".to_owned(),
            source: source.to_owned(),
            scope,
            origin: SourceOrigin::TopLevel,
            base_dir: None,
            changelog_path: None,
        }
    }

    #[test]
    fn extension_commands_carry_the_scope_tag_the_original_prefixes() {
        // `getAutocompleteSourceTag`: a built-in is untagged; a discovered extension is `[u]`/`[p]`;
        // a package names itself after the scope, and a git source is `[u:git:host/path@ref]`.
        assert_eq!(
            autocomplete_source_tag(&info("builtin", SourceScope::User)),
            None
        );
        assert_eq!(
            autocomplete_source_tag(&info("auto", SourceScope::User)),
            Some("u".to_owned())
        );
        assert_eq!(
            autocomplete_source_tag(&info("local", SourceScope::Project)),
            Some("p".to_owned())
        );
        assert_eq!(
            autocomplete_source_tag(&info("npm:pi-goal-x", SourceScope::User)),
            Some("u:npm:pi-goal-x".to_owned())
        );
        assert_eq!(
            autocomplete_source_tag(&info("git:github:acme/tools@v1", SourceScope::Temporary)),
            Some("t:git:github.com/acme/tools@v1".to_owned())
        );
    }

    #[test]
    fn the_palette_description_is_tagged_only_when_there_is_a_source() {
        // `prefixAutocompleteDescription`: `[u] description`, `[u]` alone, or the bare description.
        assert_eq!(
            prefix_autocomplete_description("Draft a goal.", &info("auto", SourceScope::User)),
            Some("[u] Draft a goal.".to_owned())
        );
        assert_eq!(
            prefix_autocomplete_description("", &info("auto", SourceScope::User)),
            Some("[u]".to_owned())
        );
        assert_eq!(
            prefix_autocomplete_description(
                "Manage MCP servers",
                &info("builtin", SourceScope::User)
            ),
            Some("Manage MCP servers".to_owned())
        );
    }
}

#[cfg(test)]
mod custom_model_tests {
    use super::*;

    #[test]
    fn partial_custom_models_inherit_provider_fields_and_keep_reasoning() {
        let config = JsonValue::parse(r#"{"local":{"api":"openai-completions","baseUrl":"http://127.0.0.1:1/v1","models":[{"id":"demo","reasoning":true,"maxTokens":8192}]}}"#).unwrap();
        let models = models_for("local", config.as_object());
        assert_eq!(models.len(), 1);
        let model = &models[0];
        assert_eq!(model.provider.as_str(), "local");
        assert_eq!(model.api.as_str(), "openai-completions");
        assert_eq!(model.base_url, "http://127.0.0.1:1/v1");
        assert!(model.reasoning);
        assert_eq!(model.max_tokens.get(), 8192.0);
        assert!(
            crate::core::agent_session::model_selection::available_levels(Some(model))
                .contains(&ModelThinkingLevel::High)
        );
    }
}

#[cfg(test)]
mod editor_theme_tests {
    use super::*;
    use crate::modes::interactive::theme::theme::theme_by_name;
    use dpi_tui::colors::TerminalColorMode;

    #[test]
    fn editor_and_completion_colors_follow_theme_replacement() {
        let dark = Arc::new(theme_by_name("dark", TerminalColorMode::Truecolor).unwrap());
        let light = Arc::new(theme_by_name("light", TerminalColorMode::Truecolor).unwrap());
        let current = Rc::new(RefCell::new(Arc::clone(&dark)));
        let theme = live_editor_theme(Rc::clone(&current));
        assert_eq!((theme.border_color)("x"), dark.fg("borderMuted", "x"));
        assert_eq!(
            (theme.select_list.selected_text)("x"),
            dark.fg("accent", "x")
        );
        *current.borrow_mut() = Arc::clone(&light);
        assert_eq!((theme.border_color)("x"), light.fg("borderMuted", "x"));
        assert_eq!(
            (theme.select_list.selected_text)("x"),
            light.fg("accent", "x")
        );
        assert_eq!((theme.select_list.description)("x"), light.fg("muted", "x"));
    }
}

#[cfg(test)]
mod queue_restore_tests {
    use super::restored_queue_text;

    #[test]
    fn queued_text_precedes_the_existing_draft() {
        assert_eq!(
            restored_queue_text(vec!["steer".into()], vec!["later".into()], "draft"),
            "steer\n\nlater\n\ndraft"
        );
        assert_eq!(
            restored_queue_text(vec!["steer".into()], vec![], "  "),
            "steer"
        );
    }
}

#[cfg(test)]
mod settings_persistence_tests {
    use super::*;

    #[test]
    fn default_model_is_saved_and_preserves_existing_settings() {
        let directory = std::env::temp_dir().join(format!("dpi-settings-{}", std::process::id()));
        let project = directory.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(directory.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
        let settings = AppSettings::shared(&project, &directory, true);
        assert!(
            !project
                .join(crate::config::DEFAULT_CONFIG_DIR_NAME)
                .exists()
        );
        assert!(settings.set_default_model_and_provider("openai", "example"));
        assert!(settings.set_enabled_models(vec!["openai/example".into()]));
        assert!(settings.set_compaction_enabled(false));
        assert!(settings.set_steering_mode(dpi_agent::QueueMode::All));
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(directory.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["theme"], "dark");
        assert_eq!(saved["defaultProvider"], "openai");
        assert_eq!(saved["defaultModel"], "example");
        assert_eq!(saved["enabledModels"][0], "openai/example");
        assert_eq!(saved["compaction"]["enabled"], false);
        assert_eq!(saved["steeringMode"], "all");
        assert!(
            !project
                .join(crate::config::DEFAULT_CONFIG_DIR_NAME)
                .exists()
        );
        std::fs::write(
            directory.join("settings.json"),
            r#"{"retry":{"enabled":true}}"#,
        )
        .unwrap();
        settings.reload().unwrap();
        assert!(settings.retry_enabled());
        std::fs::write(directory.join("settings.json"), "{bad").unwrap();
        assert!(settings.reload().is_err());
        assert!(settings.retry_enabled());
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod prompt_resources_tests {
    use super::*;

    #[tokio::test]
    async fn rendered_sections_include_project_context_after_rebuilding() {
        let directory = std::env::temp_dir().join(format!("dpi-prompt-{}", std::process::id()));
        let project = directory.join("project");
        let agent = directory.join("agent");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(project.join("AGENTS.md"), "prompt context marker").unwrap();
        let args = Args {
            no_skills: Some(true),
            no_prompt_templates: Some(true),
            no_themes: Some(true),
            ..Args::default()
        };
        let resources = AppResources::load(
            project.to_str().unwrap(),
            agent.to_str().unwrap(),
            true,
            &args,
        )
        .await
        .unwrap();
        let snapshot = ResourceSnapshot {
            system_prompt: resources.system_prompt(),
            append_system_prompt: resources.append_system_prompt().join("\n\n"),
            skills: resources.skills(),
            context_files: resources.context_files(),
        };
        let prompt = HostPrompt::new(
            project.to_string_lossy().into_owned(),
            Vec::new(),
            resources,
        );
        let mut state = PromptOptionsState::default();
        state.sections = prompt.sections(&state, &snapshot);
        let rendered = prompt.render(&state, &snapshot);
        assert!(rendered.contains("prompt context marker"));
        assert_eq!(rendered.matches("<project_context>").count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Seam adapters: delegation to the ported managers, with no silent stand-ins.
// ---------------------------------------------------------------------------

/// The settings the session reads, loaded from the real manager once at startup.
///
/// `SettingsManager` owns a `Box<dyn SettingsStorage>` that is not `Send`, so it cannot live behind
/// the `Send + Sync` settings seam. Copying the values the seam reads at construction keeps the real
/// files as the source of truth and makes the copy safe to share with the agent thread.
struct SettingsData {
    trusted: bool,
    image_auto_resize: bool,
    shell_command_prefix: String,
    shell_path: Option<String>,
    /// `cacheWarming`: `off`, `streaming` or `idle`.
    cache_warming_mode: crate::core::cache_warmer::CacheWarmingMode,
    compaction: CompactionSettings,
    branch_summary: crate::core::agent_session::seams::BranchSummarySettings,
    retry: crate::core::agent_session::seams::RetrySettings,
    steering: dpi_agent::QueueMode,
    follow_up: dpi_agent::QueueMode,
    default_thinking_level: Option<ModelThinkingLevel>,
    model_thinking_levels: Vec<(String, ModelThinkingLevel)>,
    default_provider: Option<String>,
    default_model: Option<String>,
    default_tools: Option<Vec<String>>,
    enabled_models: Option<Vec<String>>,
    theme: Option<String>,
    /// `quietStartup`: false, true, or the `"header"` middle setting.
    quiet_startup: QuietStartup,
    /// `lastChangelogVersion`: the version whose notes the startup transcript has already shown.
    last_changelog_version: Option<String>,
    /// `outputPad`: the horizontal padding of transcript output, which bash output shares.
    output_pad: usize,
    enable_skill_commands: bool,
    block_images: bool,
}

impl SettingsData {
    fn load(manager: &SettingsManager) -> Self {
        let model_thinking_levels = manager
            .value_at("modelThinkingLevels")
            .and_then(serde_json::Value::as_object)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|(key, value)| {
                        let name = value.as_str()?;
                        Some((
                            key.clone(),
                            serde_json::from_str(&format!("\"{name}\"")).ok()?,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            trusted: manager.is_project_trusted(),
            image_auto_resize: manager.bool_at("images.autoResize").unwrap_or(false),
            shell_command_prefix: manager.string_at("shellCommandPrefix").unwrap_or_default(),
            shell_path: manager.string_at("shellPath"),
            cache_warming_mode: crate::core::cache_warmer::CacheWarmingMode::from_setting(
                manager.string_at("cacheWarming").as_deref(),
            ),
            compaction: CompactionSettings {
                enabled: manager.bool_at("compaction.enabled").unwrap_or(true),
                reserve_tokens: manager
                    .number_at("compaction.reserveTokens")
                    .unwrap_or(16_384.0),
                keep_recent_tokens: manager
                    .number_at("compaction.keepRecentTokens")
                    .unwrap_or(20_000.0),
            },
            branch_summary: crate::core::agent_session::seams::BranchSummarySettings {
                reserve_tokens: manager
                    .number_at("branchSummary.reserveTokens")
                    .unwrap_or(16_384.0),
                skip_prompt: manager.bool_at("branchSummary.skipPrompt").unwrap_or(false),
            },
            retry: crate::core::agent_session::seams::RetrySettings {
                enabled: manager.bool_at("retry.enabled").unwrap_or(false),
                max_retries: manager.number_at("retry.maxRetries").unwrap_or(0.0) as u32,
                base_delay_ms: manager.number_at("retry.baseDelayMs").unwrap_or(1000.0),
                max_agent_delay_ms: manager
                    .number_at("retry.maxAgentDelayMs")
                    .unwrap_or(crate::settings_defaults::DEFAULT_MAX_AGENT_RETRY_DELAY_MS as f64),
            },
            steering: queue_mode(manager.string_at("steeringMode").as_deref()),
            follow_up: queue_mode(manager.string_at("followUpMode").as_deref()),
            default_thinking_level: manager
                .string_at("defaultThinkingLevel")
                .and_then(|level| serde_json::from_str(&format!("\"{level}\"")).ok()),
            model_thinking_levels,
            default_provider: manager.string_at("defaultProvider"),
            default_model: manager.string_at("defaultModel"),
            default_tools: manager
                .value_at("defaultTools")
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
            enabled_models: manager
                .value_at("enabledModels")
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
            theme: manager.string_at("theme"),
            output_pad: manager.number_at("outputPad").unwrap_or(1.0).max(0.0) as usize,
            last_changelog_version: manager.string_at("lastChangelogVersion"),
            quiet_startup: match manager.value_at("quietStartup") {
                Some(value) if value.as_bool() == Some(false) => QuietStartup::False,
                Some(value) if value.as_str() == Some("header") => QuietStartup::Header,
                Some(value) if value.as_bool() == Some(true) => QuietStartup::True,
                _ => QuietStartup::False,
            },
            enable_skill_commands: manager.bool_at("enableSkillCommands").unwrap_or(true),
            block_images: manager.bool_at("blockImages").unwrap_or(false),
        }
    }
}

/// The snapshot as both the construction-time and the turn-time settings view.
struct AppSettings {
    data: Mutex<SettingsData>,
    cwd: PathBuf,
    agent_dir: PathBuf,
    trusted: bool,
    write_error: Mutex<Option<String>>,
    /// The same object as the `SettingsStore` view; set once after the `Arc` exists.
    ///
    /// shortcut: the self-reference lives for the process, which is the lifetime of a CLI session.
    view: OnceLock<Arc<dyn SettingsStore>>,
}

impl AppSettings {
    fn shared(cwd: &Path, agent_dir: &Path, trusted: bool) -> Arc<Self> {
        let manager = Self::manager(cwd, agent_dir, trusted);
        let settings = Arc::new(Self {
            data: Mutex::new(SettingsData::load(&manager)),
            cwd: cwd.to_owned(),
            agent_dir: agent_dir.to_owned(),
            trusted,
            write_error: Mutex::new(None),
            view: OnceLock::new(),
        });
        let _ = settings
            .view
            .set(Arc::clone(&settings) as Arc<dyn SettingsStore>);
        settings
    }

    fn manager(cwd: &Path, agent_dir: &Path, trusted: bool) -> SettingsManager {
        SettingsManager::new(
            Box::new(FileSettingsStorage::new(
                cwd,
                agent_dir,
                crate::config::DEFAULT_CONFIG_DIR_NAME,
                Box::new(DirectorySettingsLock),
            )),
            trusted,
        )
    }

    fn save_global(&self, values: &[(&str, serde_json::Value)]) -> bool {
        let mut manager = Self::manager(&self.cwd, &self.agent_dir, self.trusted);
        if let Some(error) = manager.global_load_error() {
            *self.write_error.lock().expect("settings error lock") = Some(error.to_string());
            return false;
        }
        for (key, value) in values {
            manager.set_global(key, value.clone());
        }
        match manager.flush(SettingsScope::Global) {
            Ok(()) => true,
            Err(error) => {
                *self.write_error.lock().expect("settings error lock") = Some(error);
                false
            }
        }
    }

    /// `getLastChangelogVersion`.
    fn last_changelog_version(&self) -> Option<String> {
        self.data
            .lock()
            .expect("settings lock")
            .last_changelog_version
            .clone()
    }

    /// `setLastChangelogVersion`: the global document, written at once.
    ///
    /// The in-memory value moves even when the write fails, which is what the original's
    /// set-then-queue does; the failure itself is left in `write_error` for the UI to report.
    fn set_last_changelog_version(&self, version: &str) {
        let _ = self.save_global(&[("lastChangelogVersion", serde_json::json!(version))]);
        self.data
            .lock()
            .expect("settings lock")
            .last_changelog_version = Some(version.to_owned());
    }
}

impl SettingsStore for AppSettings {
    fn cache_warming_mode(&self) -> crate::core::cache_warmer::CacheWarmingMode {
        self.data.lock().expect("settings lock").cache_warming_mode
    }

    fn is_project_trusted(&self) -> bool {
        self.data.lock().expect("settings lock").trusted
    }
    fn image_auto_resize(&self) -> bool {
        self.data.lock().expect("settings lock").image_auto_resize
    }
    fn shell_command_prefix(&self) -> String {
        self.data
            .lock()
            .expect("settings lock")
            .shell_command_prefix
            .clone()
    }
    fn shell_path(&self) -> Option<String> {
        self.data.lock().expect("settings lock").shell_path.clone()
    }
    fn compaction_settings(&self, _model: Option<&Model>) -> CompactionSettings {
        self.data.lock().expect("settings lock").compaction
    }
    fn branch_summary_settings(&self) -> crate::core::agent_session::seams::BranchSummarySettings {
        self.data.lock().expect("settings lock").branch_summary
    }
    fn retry_settings(&self) -> crate::core::agent_session::seams::RetrySettings {
        self.data.lock().expect("settings lock").retry
    }
    fn compaction_enabled(&self) -> bool {
        self.data.lock().expect("settings lock").compaction.enabled
    }
    fn set_compaction_enabled(&self, enabled: bool) -> bool {
        if !self.save_global(&[("compaction.enabled", serde_json::json!(enabled))]) {
            return false;
        }
        self.data.lock().expect("settings lock").compaction.enabled = enabled;
        true
    }
    fn retry_enabled(&self) -> bool {
        self.data.lock().expect("settings lock").retry.enabled
    }
    fn set_retry_enabled(&self, enabled: bool) -> bool {
        if !self.save_global(&[("retry.enabled", serde_json::json!(enabled))]) {
            return false;
        }
        self.data.lock().expect("settings lock").retry.enabled = enabled;
        true
    }
    fn steering_mode(&self) -> dpi_agent::QueueMode {
        self.data.lock().expect("settings lock").steering
    }
    fn set_steering_mode(&self, mode: dpi_agent::QueueMode) -> bool {
        if !self.save_global(&[("steeringMode", serde_json::json!(queue_mode_name(mode)))]) {
            return false;
        }
        self.data.lock().expect("settings lock").steering = mode;
        true
    }
    fn follow_up_mode(&self) -> dpi_agent::QueueMode {
        self.data.lock().expect("settings lock").follow_up
    }
    fn set_follow_up_mode(&self, mode: dpi_agent::QueueMode) -> bool {
        if !self.save_global(&[("followUpMode", serde_json::json!(queue_mode_name(mode)))]) {
            return false;
        }
        self.data.lock().expect("settings lock").follow_up = mode;
        true
    }
    fn model_thinking_level(&self, provider: &str, model_id: &str) -> Option<ModelThinkingLevel> {
        let key = format!("{provider}/{model_id}");
        self.data
            .lock()
            .expect("settings lock")
            .model_thinking_levels
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, level)| *level)
    }
    fn default_thinking_level(&self) -> Option<ModelThinkingLevel> {
        self.data
            .lock()
            .expect("settings lock")
            .default_thinking_level
    }
    fn set_default_thinking_level(&self, level: ModelThinkingLevel) -> bool {
        if !self.save_global(&[("defaultThinkingLevel", serde_json::json!(level))]) {
            return false;
        }
        self.data
            .lock()
            .expect("settings lock")
            .default_thinking_level = Some(level);
        true
    }
    fn set_default_model_and_provider(&self, provider: &str, model_id: &str) -> bool {
        if !self.save_global(&[
            ("defaultProvider", serde_json::json!(provider)),
            ("defaultModel", serde_json::json!(model_id)),
        ]) {
            return false;
        }
        let mut data = self.data.lock().expect("settings lock");
        data.default_provider = Some(provider.to_owned());
        data.default_model = Some(model_id.to_owned());
        true
    }
    fn enabled_models(&self) -> Option<Vec<String>> {
        self.data
            .lock()
            .expect("settings lock")
            .enabled_models
            .clone()
    }
    fn set_enabled_models(&self, patterns: Vec<String>) -> bool {
        if !self.save_global(&[("enabledModels", serde_json::json!(patterns))]) {
            return false;
        }
        self.data.lock().expect("settings lock").enabled_models = Some(patterns);
        true
    }
    fn default_tools(&self) -> Option<Vec<String>> {
        self.data
            .lock()
            .expect("settings lock")
            .default_tools
            .clone()
    }
    fn theme(&self) -> Option<String> {
        self.data.lock().expect("settings lock").theme.clone()
    }
    fn reload(&self) -> Result<(), String> {
        let manager = Self::manager(&self.cwd, &self.agent_dir, self.trusted);
        if let Some(error) = manager.global_load_error().or(manager.project_load_error()) {
            let error = error.to_owned();
            *self.write_error.lock().expect("settings error lock") = Some(error.clone());
            return Err(error);
        }
        *self.data.lock().expect("settings lock") = SettingsData::load(&manager);
        Ok(())
    }
}

impl SessionSettings for AppSettings {
    fn settings(&self) -> &Arc<dyn SettingsStore> {
        self.view
            .get()
            .expect("the settings view is set by `AppSettings::shared`")
    }
    fn default_provider(&self) -> Option<String> {
        self.data
            .lock()
            .expect("settings lock")
            .default_provider
            .clone()
    }
    fn default_model(&self) -> Option<String> {
        self.data
            .lock()
            .expect("settings lock")
            .default_model
            .clone()
    }
    fn default_thinking_level(&self) -> Option<ModelThinkingLevel> {
        SettingsStore::default_thinking_level(self)
    }
    fn model_thinking_level(&self, provider: &str, model_id: &str) -> Option<ModelThinkingLevel> {
        SettingsStore::model_thinking_level(self, provider, model_id)
    }
    fn all_model_thinking_levels(&self) -> Vec<(String, ModelThinkingLevel)> {
        self.data
            .lock()
            .expect("settings lock")
            .model_thinking_levels
            .clone()
    }
    fn default_tools(&self) -> Option<Vec<String>> {
        SettingsStore::default_tools(self)
    }
    fn block_images(&self) -> bool {
        self.data.lock().expect("settings lock").block_images
    }
}

/// The queue-mode spelling is the settings file's, shared by both mode fields.
fn queue_mode(name: Option<&str>) -> dpi_agent::QueueMode {
    match name {
        Some("all") | Some("allAtOnce") => dpi_agent::QueueMode::All,
        _ => dpi_agent::QueueMode::OneAtATime,
    }
}

fn queue_mode_name(mode: dpi_agent::QueueMode) -> &'static str {
    match mode {
        dpi_agent::QueueMode::All => "all",
        dpi_agent::QueueMode::OneAtATime => "one-at-a-time",
    }
}

/// The file-backed transcript store as the session's seam.
struct AppStore(Arc<SessionManager>);

impl AppStore {
    fn new(manager: Arc<SessionManager>) -> Self {
        Self(manager)
    }
}

impl SessionStore for AppStore {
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
        seam_entries(self.0.branch(None))
    }
    fn branch_entries(&self) -> Vec<crate::session_manager::SessionEntry> {
        self.0.branch(None)
    }
    fn entries(&self) -> Vec<SessionEntry> {
        seam_entries(self.0.entries())
    }
    fn entry(&self, id: &str) -> Option<SessionEntry> {
        self.0.entry(id).and_then(seam_entry)
    }
    fn parent_of(&self, id: &str) -> Option<String> {
        match self.0.entry(id) {
            Some(crate::session_manager::SessionEntry::Message { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::ThinkingLevelChange {
                parent_id, ..
            })
            | Some(crate::session_manager::SessionEntry::ModelChange { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::Compaction { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::BranchSummary { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::Custom { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::CustomMessage { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::ContextEdit { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::Label { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::SessionInfo { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::Usage { parent_id, .. })
            | Some(crate::session_manager::SessionEntry::Unknown { parent_id, .. }) => parent_id,
            None => None,
        }
    }
    fn leaf_id(&self) -> Option<String> {
        self.0.leaf_id()
    }
    fn projection(&self) -> SessionProjection {
        SessionProjection {
            messages: self.0.build_session_projection().messages,
            entries: self
                .0
                .build_session_projection()
                .entries
                .into_iter()
                .map(|entry| ProjectedEntry {
                    source_entry_id: entry.source_entry.id().to_owned(),
                    messages: entry.messages,
                })
                .collect(),
        }
    }
    fn append_message(&self, message: dpi_agent::AgentMessage) -> String {
        self.0.append_agent_message(&message)
    }
    fn append_usage(
        &self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: &dpi_ai_core::Usage,
        note: Option<&str>,
    ) -> crate::core::cache_warmer::WarmUsageEntry {
        crate::core::cache_warmer::WarmUsageEntry::from_entry(
            &self.0.append_usage(kind, provider, model, usage, note),
        )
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
        // shortcut: an invalid edit is reported to the caller as an empty id; the session only uses
        // this path for entries it just wrote, which are always editable.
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
        _from_extension: bool,
        usage: Option<Usage>,
    ) -> String {
        self.0.append_compaction(
            summary,
            Some(first_kept_entry_id),
            tokens_before,
            details,
            Some(_from_extension),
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
        // shortcut: boundary previews are unavailable; no selector calls them in this slice.
        None
    }
}

/// The file entry's view for the session, keeping the id and the payloads it reads.
fn seam_entries(entries: Vec<crate::session_manager::SessionEntry>) -> Vec<SessionEntry> {
    entries.into_iter().filter_map(seam_entry).collect()
}

fn seam_entry(entry: crate::session_manager::SessionEntry) -> Option<SessionEntry> {
    use crate::session_manager::SessionEntry as File;
    match entry {
        File::Message { id, message, .. } => serde_json::from_str(&message.to_json_text())
            .ok()
            .map(|message| SessionEntry::Message { id, message }),
        File::ThinkingLevelChange {
            id, thinking_level, ..
        } => serde_json::from_str(&format!("\"{thinking_level}\""))
            .ok()
            .map(|level| SessionEntry::ThinkingLevelChange { id, level }),
        File::ModelChange {
            id,
            provider,
            model_id,
            ..
        } => Some(SessionEntry::ModelChange {
            id,
            provider,
            model_id,
        }),
        File::Compaction {
            id,
            summary,
            tokens_before,
            timestamp,
            usage,
            ..
        } => Some(SessionEntry::Compaction {
            id,
            timestamp_ms: crate::session_manager::store::timestamp_ms_from_iso(&timestamp)
                .unwrap_or(0.0),
            summary,
            tokens_before: tokens_before as i64,
            usage: usage.and_then(|value| serde_json::from_str(&value.to_json_text()).ok()),
        }),
        File::BranchSummary {
            id,
            summary,
            usage,
            timestamp,
            ..
        } => Some(SessionEntry::BranchSummary {
            id,
            summary,
            timestamp_ms: crate::session_manager::store::timestamp_ms_from_iso(&timestamp)
                .unwrap_or(0.0),
            usage: usage.and_then(|value| serde_json::from_str(&value.to_json_text()).ok()),
        }),
        File::Usage {
            id,
            provider,
            model,
            usage,
            ..
        } => serde_json::from_str(&usage.to_json_text())
            .ok()
            .map(|usage| SessionEntry::Usage {
                id,
                provider,
                model,
                usage,
            }),
        File::ContextEdit {
            id,
            target_id,
            replacement,
            ..
        } => Some(SessionEntry::ContextEdit {
            id,
            target_id,
            replacement,
        }),
        other => Some(SessionEntry::Other {
            id: other.id().to_owned(),
            kind: kind_of(&other).to_owned(),
        }),
    }
}

/// The kind of a file entry the seam walks but does not interpret.
fn kind_of(entry: &crate::session_manager::SessionEntry) -> &'static str {
    use crate::session_manager::SessionEntry as File;
    match entry {
        File::Custom { .. } => "custom",
        File::CustomMessage { .. } => "custom_message",
        File::Label { .. } => "label",
        File::SessionInfo { .. } => "session_info",
        File::Unknown { .. } => "unknown",
        _ => "message",
    }
}

/// The session manager as the SDK's target and cwd view.
struct AppTargets {
    store: Arc<dyn SessionStore>,
    cwd: String,
    session_dir: String,
    persisted: bool,
    session_file: Option<String>,
}

impl SessionCwdSource for AppTargets {
    fn cwd(&self) -> &str {
        &self.cwd
    }
    fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }
}

impl SessionTargets for AppTargets {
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

/// The session file the host currently has open.
///
/// The session reads its transcript through the `SessionStore` seam, which has no tree; the tree selector
/// reads `SessionManager::tree`, which does. A replacement installs the new file here, so the selector
/// always reads the session the user is looking at.
struct SessionSlot(Mutex<Option<Arc<SessionManager>>>);

impl SessionSlot {
    fn new(manager: Arc<SessionManager>) -> Self {
        Self(Mutex::new(Some(manager)))
    }

    fn set(&self, manager: Arc<SessionManager>) {
        *self.0.lock().expect("session slot lock") = Some(manager);
    }

    fn manager(&self) -> Option<Arc<SessionManager>> {
        self.0.lock().expect("session slot lock").clone()
    }
}

/// Wraps a `SessionManager` as the runtime's targets and records it in the slot.
fn targets_for(manager: Arc<SessionManager>, slot: &SessionSlot) -> Arc<dyn SessionTargets> {
    slot.set(Arc::clone(&manager));
    Arc::new(AppTargets {
        store: Arc::new(AppStore::new(Arc::clone(&manager))),
        cwd: manager.cwd(),
        session_dir: manager.session_dir(),
        persisted: manager.is_persisted(),
        session_file: manager.session_file(),
    })
}

/// `SessionManager.open`, `create` and `inMemory`, as the runtime's factory.
struct InteractiveSessionFactory {
    agent_dir: String,
    slot: Arc<SessionSlot>,
}

impl InteractiveSessionFactory {
    fn wrap(&self, manager: SessionManager) -> Arc<dyn SessionTargets> {
        targets_for(Arc::new(manager), &self.slot)
    }
}

impl SessionFactory for InteractiveSessionFactory {
    fn open(
        &self,
        path: &str,
        session_dir: Option<&str>,
        cwd_override: Option<&str>,
    ) -> Result<Arc<dyn SessionTargets>, String> {
        Ok(self.wrap(SessionManager::open(
            path,
            session_dir,
            cwd_override,
            Arc::new(crate::session_manager::SystemSessionClock),
            crate::utils::paths::host_path_platform(),
        )))
    }

    fn create(
        &self,
        cwd: &str,
        session_dir: &str,
        parent_session: Option<&str>,
    ) -> Result<Arc<dyn SessionTargets>, String> {
        Ok(self.wrap(SessionManager::create(
            cwd,
            Some(session_dir),
            crate::session_manager::NewSessionOptions {
                parent_session: parent_session.map(str::to_owned),
                ..Default::default()
            },
            Arc::new(crate::session_manager::SystemSessionClock),
            crate::utils::paths::host_path_platform(),
            &self.agent_dir,
        )))
    }

    fn in_memory(&self, cwd: &str, parent_session: Option<&str>) -> Arc<dyn SessionTargets> {
        self.wrap(SessionManager::in_memory(
            cwd,
            crate::session_manager::NewSessionOptions {
                parent_session: parent_session.map(str::to_owned),
                ..Default::default()
            },
            None,
            Arc::new(crate::session_manager::SystemSessionClock),
            crate::utils::paths::host_path_platform(),
        ))
    }
}

/// The extension lifecycle a replacement runs.
///
/// `session_shutdown` is dispatched by `AgentSessionRuntime::teardown_current` through the session's
/// extension runtime, and the two cancellable events are asked of the runner there too; this seam is
/// only for what no extension owns, so a replacement cannot be vetoed through it.
struct ScriptedTeardown;

impl SessionTeardown for ScriptedTeardown {
    fn before_switch(&self, _reason: StartReason, _target_session_file: Option<&str>) -> bool {
        false
    }

    fn before_fork(&self, _entry_id: &str, _position: ForkPosition) -> bool {
        false
    }

    fn shutdown(&self, _reason: StartReason, _target_session_file: Option<&str>) {}
}

/// Service adapter; session resources and scripted extensions are bound separately.
struct EmptyResourceLoader;

impl ResourceLoader for EmptyResourceLoader {
    fn extensions(&self) -> LoadExtensionsResult {
        LoadExtensionsResult::default()
    }
    fn runtime_queues(&self) -> &Arc<ExtensionRuntimeQueues> {
        static QUEUES: std::sync::OnceLock<Arc<ExtensionRuntimeQueues>> =
            std::sync::OnceLock::new();
        QUEUES.get_or_init(|| Arc::new(ExtensionRuntimeQueues::default()))
    }
    fn reload(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The ported system-prompt builder, bound to this host's cwd and coding tools.
struct HostPrompt {
    cwd: String,
    snippets: Vec<(String, String)>,
    resources: Arc<AppResources>,
}

impl HostPrompt {
    fn new(cwd: String, snippets: Vec<(String, String)>, resources: Arc<AppResources>) -> Self {
        Self {
            cwd,
            snippets,
            resources,
        }
    }

    fn options(
        &self,
        state: &PromptOptionsState,
        resources: &ResourceSnapshot,
    ) -> BuildSystemPromptOptions {
        // The live registry's snippets first, then the set this builder was created with: a tool an
        // extension registers while the session runs (`wait` in an installed extension) is not in the
        // startup list, and its `promptSnippet` is what the `<tools>` block prints. Reading only the
        // startup list listed `read`/`bash`/`edit`/`write` and dropped every later tool.
        let mut snippets = dpi_ai_core::json::OrderedMap::new();
        for (name, snippet) in &self.snippets {
            snippets.insert(name.clone(), snippet.clone());
        }
        for (name, snippet) in &state.tool_snippets {
            snippets.insert(name.clone(), snippet.clone());
        }
        let mut sections = dpi_ai_core::json::OrderedMap::new();
        for (name, text) in &state.sections {
            // `tools` and `rules` are regenerated below from `selected_tools` plus the snippet and
            // guideline maps, so carrying the session's rendered copies through would make the
            // builder's own output lose to the older text - a tool an extension registered during
            // this dispatch would be declared but never listed. The other sections are carried
            // through because a handler's edits to them (and the `mcp_servers` insertion) are what
            // `options.sections` is for.
            if name != "preamble" && name != "tools" && name != "rules" {
                // Session state holds rendered sections; the builder expects their inner text.
                let opening = format!("<{name}>\n");
                let closing = format!("\n</{name}>");
                let content = text
                    .strip_prefix(&opening)
                    .and_then(|text| text.strip_suffix(&closing))
                    .unwrap_or(text);
                sections.insert(name.clone(), content.to_owned());
            }
        }
        // The `mcp_servers` section, `renderServersSection(servers)`: the MCP extension publishes the
        // connected servers through a weak handle, so the section reflects them at each render rather
        // than at build time. Absent when no server is configured, as in the original.
        if let Some(section) = crate::extensions::mcp::index::prompt_servers_section() {
            sections.insert("mcp_servers".to_owned(), section);
        }
        // The `<rules>` block is the active tools' own guideline bullets, in declaration order. The
        // session's prompt state carries them; the empty map here is why the interactive prompt had
        // only the closing rules while the print mode listed every tool's guidance.
        let mut guidelines = dpi_ai_core::json::OrderedMap::new();
        for (name, rules) in &state.tool_guidelines {
            guidelines.insert(name.clone(), rules.clone());
        }
        let hidden_skills = self.resources.hidden_skills();
        BuildSystemPromptOptions {
            custom_prompt: state.custom_prompt.clone(),
            force_system_prompt: state.force_system_prompt.clone(),
            selected_tools: Some(state.selected_tools.clone()),
            hidden_tools: state.hidden_tools.clone(),
            tool_snippets: snippets,
            tool_guidelines: guidelines,
            append_system_prompt: if resources.append_system_prompt.is_empty() {
                state.append_system_prompt.clone()
            } else {
                resources.append_system_prompt.clone()
            },
            prompt_guidelines: Vec::new(),
            sections,
            cwd: self.cwd.clone(),
            context_files: resources.context_files.clone(),
            skills: resources
                .skills
                .iter()
                .map(|skill| skill_of(skill, &hidden_skills))
                .collect(),
        }
    }
}

fn skill_of(
    skill: &Skill,
    hidden: &std::collections::BTreeSet<String>,
) -> crate::core::system_prompt::PromptSkill {
    crate::core::system_prompt::PromptSkill {
        name: skill.name.clone(),
        description: skill.description.clone(),
        file_path: skill.file_path.clone(),
        disable_model_invocation: hidden.contains(&skill.file_path),
    }
}

impl SystemPromptBuilder for HostPrompt {
    fn sections(
        &self,
        options: &PromptOptionsState,
        resources: &ResourceSnapshot,
    ) -> Vec<(String, String)> {
        let input = self.options(options, resources);
        build_system_prompt_sections(&input, &crate::config::get_package_dir(""))
            .map(|sections| {
                sections
                    .iter_in_property_order()
                    .map(|(name, text)| (name.to_owned(), text.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn render(&self, options: &PromptOptionsState, resources: &ResourceSnapshot) -> String {
        let input = self.options(options, resources);
        build_system_prompt(&input, &crate::config::get_package_dir(""))
            .unwrap_or_else(|_| "You are a coding assistant.".to_owned())
    }
}

#[cfg(test)]
mod renderer_mode_tests {
    use super::*;

    /// A settings facade that answers the five members `fullscreen_options` and `tui_mode` read.
    struct Modes {
        tui: Option<String>,
        exit: Option<String>,
    }

    impl SettingsMenuSettings for Modes {
        fn get(&self, path: &str) -> Option<serde_json::Value> {
            match path {
                "tuiMode" => self.tui.clone().map(serde_json::Value::from),
                "fullscreenExitOutput" => self.exit.clone().map(serde_json::Value::from),
                _ => None,
            }
        }

        fn set(&self, _: &str, _: serde_json::Value) -> Result<(), String> {
            Ok(())
        }
    }

    /// `getTuiMode`: `regular` only for an explicit `"regular"`; anything else is fullscreen.
    #[test]
    fn the_mode_is_fullscreen_unless_the_setting_says_regular() {
        assert_eq!(
            renderer_mode(
                None,
                &Modes {
                    tui: None,
                    exit: None
                }
            ),
            RendererMode::Fullscreen,
            "the default is fullscreen"
        );
        assert_eq!(
            renderer_mode(
                None,
                &Modes {
                    tui: Some("regular".to_owned()),
                    exit: None
                }
            ),
            RendererMode::Regular
        );
        assert_eq!(
            renderer_mode(
                None,
                &Modes {
                    tui: Some("nonsense".to_owned()),
                    exit: None
                }
            ),
            RendererMode::Fullscreen,
            "an unknown value is not regular"
        );
    }

    /// `--tui-mode` wins over the setting, which is what the original's constructor does.
    #[test]
    fn the_flag_wins_over_the_setting() {
        let store = Modes {
            tui: Some("fullscreen".to_owned()),
            exit: None,
        };
        assert_eq!(
            renderer_mode(Some(crate::cli::args::TuiMode::Regular), &store),
            RendererMode::Regular
        );
    }

    /// The `/settings` row reports the mode the renderer actually uses.
    #[test]
    fn the_settings_row_reports_the_real_mode() {
        assert_eq!(settings_mode(RendererMode::Fullscreen), TuiMode::Fullscreen);
        assert_eq!(settings_mode(RendererMode::Regular), TuiMode::Regular);
    }

    /// `stopInteractiveTui`: only a fullscreen renderer that prints a resume hint keeps its frame.
    #[test]
    fn only_a_fullscreen_resume_hint_preserves_the_screen() {
        assert!(exit_preserves_screen(
            RendererMode::Fullscreen,
            FullscreenExitOutput::ResumeHint
        ));
        assert!(!exit_preserves_screen(
            RendererMode::Fullscreen,
            FullscreenExitOutput::Transcript
        ));
        assert!(!exit_preserves_screen(
            RendererMode::Regular,
            FullscreenExitOutput::ResumeHint
        ));
    }
}

#[cfg(test)]
mod footer_context_seam {
    use super::*;
    use dpi_agent::AgentMessage;
    use dpi_ai_core::message::{SystemContent, SystemRole};
    use dpi_ai_core::{Api, JsNumber, ProviderId, StopReason, SystemMessage};

    /// The footer's percentage comes from the provider's own figure, through the store seam it reads.
    ///
    /// The renderer's [`AppStore`] is the `SessionStore` the TUI host hands to the components: its
    /// `branch()` and `projection()` answer from `SessionManager::build_session_projection`, not from a
    /// fixture the test built itself. Read through `&dyn SessionStore` (the shape `context_usage` takes,
    /// and the shape the footer calls), so a host that stopped rebuilding the projection would fail
    /// here even though the messages themselves are still in the session.
    ///
    /// Before the fix the estimator refused every usage on a path with no compaction or context edit -
    /// every plain conversation - so the footer charged the system prompt's characters instead: 2628
    /// tokens and 2.6% where the original showed the usage's own 17 tokens and 0.0%. The fixture-based
    /// test passed throughout because its system prompt is empty, which made the fallback look like the
    /// usage figure.
    #[test]
    fn the_context_figure_uses_the_committed_usage_not_a_character_estimate() {
        let manager = Arc::new(crate::session_manager::SessionManager::in_memory(
            "/tmp/dpi-footer-seam",
            crate::session_manager::NewSessionOptions::default(),
            None,
            Arc::new(crate::session_manager::SystemSessionClock),
            crate::utils::paths::host_path_platform(),
        ));
        // Sized like the assembled prompt in the live capture, so the character fallback is
        // unmistakable against the 17-token usage below.
        manager.append_agent_message(&AgentMessage::system(SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text("system prompt text ".repeat(600)),
            sections: None,
            tools_added: None,
            tools_removed: None,
            timestamp: JsNumber::new(0.0),
            extra: dpi_ai_core::Extra::new(),
        }));
        manager.append_agent_message(&AgentMessage::user_text("hello there", JsNumber::new(1.0)));
        let mut assistant = dpi_ai_core::AssistantMessage::pending(
            Api::from("openai-completions"),
            ProviderId::from("mock"),
            "model-1",
            JsNumber::new(2.0),
        );
        assistant
            .content
            .push(dpi_ai_core::TextContent::new("hello").into());
        assistant.stop_reason = StopReason::Stop;
        assistant.usage = Usage {
            input: JsNumber::new(12.0),
            output: JsNumber::new(5.0),
            total_tokens: JsNumber::new(17.0),
            ..Usage::zero()
        };
        manager.append_agent_message(&AgentMessage::assistant(assistant));

        let store: &dyn SessionStore = &AppStore::new(Arc::clone(&manager));
        let projection = store.projection();
        assert_eq!(
            projection.messages.len(),
            3,
            "the seam's projection holds the system, user and assistant messages"
        );
        assert!(
            projection
                .messages
                .iter()
                .any(|message| message.as_assistant().is_some()),
            "the projection the footer reads carries the assistant's reported usage"
        );
        assert_eq!(
            store.branch().len(),
            3,
            "the assistant entry is committed before the footer reads the store"
        );

        let model = Model {
            context_window: JsNumber::new(100_000.0),
            ..Model::default()
        };
        let usage = crate::core::agent_session::stats::context_usage(store, Some(&model))
            .expect("the model reports a window");
        assert_eq!(
            usage.tokens,
            Some(17.0),
            "the provider's figure, not the system prompt's characters"
        );
        assert_eq!(
            usage
                .percent
                .map(|percent| dpi_mcp::js_number::to_fixed(percent, 1)),
            Some("0.0".to_owned()),
            "the footer prints to one decimal: 17 of 100k is 0.0%"
        );
    }
}
