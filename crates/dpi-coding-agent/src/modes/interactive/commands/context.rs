// What a command handler is given, and what it asks the host to do.
//
// A handler never touches the TUI. It reads the session, writes lines through a [`CommandSink`], and
// returns a [`Dispatch`]: the host decides how a selector is mounted and how a session is replaced. That
// split is what lets every command be exercised without a terminal, and it is also why the sink has four
// methods rather than one - the original's `showStatus`, `showWarning`, `showError` and its marked-up
// banner are visibly different lines, and collapsing them would lose that.

use async_trait::async_trait;

use crate::core::agent_session::AgentSession;

use super::super::theme::theme::Theme;

/// How a [`CommandSink::section`] is framed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    /// A title and its body, with no border: `/session`, `/help`.
    Plain,
    /// A border above and below: `/changelog`, `/hotkeys`.
    Bordered,
}

/// Where a handler's visible output goes.
///
/// Implemented by the interactive driver, which turns each call into the transcript line the original
/// adds, and by the tests, which record the text.
pub trait CommandSink: Send + Sync {
    /// A dim line: `showStatus`.
    fn status(&self, message: &str);
    /// `Warning: {message}`, in the warning colour.
    fn warning(&self, message: &str);
    /// `Error: {message}`, in the error colour.
    fn error(&self, message: &str);
    /// A title and a markdown body, as the transcript blocks `/session`, `/changelog` and `/hotkeys` add.
    fn section(&self, title: &str, body: &str, frame: Frame);

    /// A status line in two tones: a confirmation, then its detail on the next line.
    ///
    /// `/debug` reports the log it wrote this way - accent for the confirmation, muted for the path -
    /// with no blank line between them. A sink that draws one colour for a status joins the two lines
    /// and keeps the text.
    fn status_pair(&self, accent: &str, muted: &str) {
        self.status(&format!("{accent}\n{muted}"));
    }
}

/// The system clipboard, as `/copy` uses it.
#[async_trait]
pub trait Clipboard: Send + Sync {
    /// Copies `text`, or reports why it could not.
    async fn copy(&self, text: &str) -> Result<(), String>;
}

/// A selector the host mounts in the editor's place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    /// `/settings`.
    Settings,
    /// `/scoped-models`.
    ScopedModels,
    /// `/model`, optionally pre-filtered.
    Model {
        /// The initial search text.
        search: Option<String>,
    },
    /// `/thinking`.
    Thinking,
    /// `/tree`.
    Tree,
    /// `/resume`.
    Session,
    /// `/trust`.
    Trust,
    /// `/fork`: the user's messages.
    Fork,
    /// `/logout`.
    Logout,
    /// `/login`, optionally scoped to one provider reference.
    Login {
        /// The provider reference the user typed.
        provider: Option<String>,
    },
    /// `/mcp`: the MCP manager.
    Mcp,
}

/// An easter egg the host draws itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EasterEgg {
    /// `/arminsayshi`.
    Armin,
    /// `/dementedelves`.
    DementedElves,
}

/// Work only the host can do: it owns the UI, the runtime and the terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostAction {
    /// Mount a selector.
    Open(Selector),
    /// `/new` through the session runtime.
    New,
    /// `/clone` through the session runtime.
    Clone,
    /// `/import`, after the host's confirmation.
    Import {
        /// The path the user typed.
        path: String,
    },
    /// `/reload`.
    Reload,
    /// `/share`.
    Share,
    /// `/bug`.
    Bug {
        /// The description the user supplied, when any.
        hint: Option<String>,
    },
    /// Run a shell command.
    Bash {
        /// The command line.
        command: String,
        /// Whether its transcript stays out of the model's context.
        exclude_from_context: bool,
    },
    /// Draw an easter egg.
    EasterEgg(EasterEgg),
}

/// What a handler decided the submission means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// The handler did everything itself, including its output.
    Done,
    /// Send this text to the session, queued when a response is streaming.
    Prompt(String),
    /// The host has to act.
    Host(HostAction),
    /// Leave the interactive mode.
    Quit,
}

/// The host facts a handler reads that are not the session's.
pub struct CommandEnvironment<'a> {
    /// The working directory, for `/debug`'s message and the trust selector.
    pub cwd: &'a str,
    /// The config directory, for the debug log path and the trust store.
    pub agent_dir: &'a str,
    /// The app's display name, which `/quit` and the trust message spell.
    pub app_name: &'a str,
    /// The theme name `/export` validates its HTML export against.
    pub theme_name: Option<String>,
    /// The terminal width `/debug` records.
    pub terminal_columns: usize,
    /// The terminal height `/debug` records.
    pub terminal_rows: usize,
}

/// Everything a handler reads and writes.
pub struct CommandContext<'a> {
    /// The live session.
    pub session: &'a AgentSession,
    /// Where visible output goes.
    pub sink: &'a dyn CommandSink,
    /// The clipboard, for `/copy`.
    pub clipboard: &'a dyn Clipboard,
    /// The host facts.
    pub environment: &'a CommandEnvironment<'a>,
    /// The rendered screen, for `/debug`; the host supplies it because only it can render.
    pub rendered_lines: &'a [String],
    /// The theme the block titles are painted with.
    pub theme: &'a Theme,
}
