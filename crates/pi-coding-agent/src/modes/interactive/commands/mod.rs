// Slash-command dispatch for the interactive mode.
//
// Every `/command` the original's editor submit path recognises lives here, one concept per file. A
// handler reads the session, writes its visible output through [`CommandSink`] and says what the host
// must do next; that keeps each command testable without a terminal and keeps the driver free of the
// command table.
//
// What is a prompt and what is not is [`command::parse`]'s answer: a line that names no command is sent to
// the session unchanged, which is also how `/skill:name`, a loaded prompt template and an extension
// command reach the session, since the session expands all three itself.

pub mod command;
pub mod context;

pub mod bug;
pub mod changelog;
pub mod clone;
mod compact;
mod copy;
mod debug;
mod easter_eggs;
mod export;
pub mod fork;
pub mod hotkeys;
pub mod import;
pub mod login;
pub mod model;
pub mod name;
pub mod new;
pub mod reload;
pub mod resume;
mod scoped_models;
mod session;
mod settings;
pub mod share;
pub mod thinking;
pub mod tree;
pub mod trust;

pub use command::{Command, parse};
pub use context::{
    Clipboard, CommandContext, CommandEnvironment, CommandSink, Dispatch, EasterEgg, Frame,
    HostAction, Selector,
};

/// Runs one submitted line: a command's handler, or a prompt for anything else.
///
/// An empty `!`/`!!` has no command to run and is submitted as text, which is what the original's
/// `if (command)` does before falling through to normal submission.
pub async fn submit(text: &str, context: &CommandContext<'_>) -> Dispatch {
    // `/mcp` is the MCP extension's command, but its TUI form is the manager view: the original's
    // handler checks `ctx.mode === "tui"` and calls `showMcpManager`. A bare `/mcp` therefore opens
    // the selector here; every other host (and `/mcp <subcommand>`) still reaches the extension,
    // which is what reports the status text where there is no manager.
    if let Some(rest) = text.trim().strip_prefix('/') {
        let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if name == "mcp"
            && args.trim().is_empty()
            && context
                .session
                .dependencies()
                .extensions
                .command("mcp")
                .is_some()
        {
            return Dispatch::Host(HostAction::Open(Selector::Mcp));
        }
    }
    match parse(text) {
        Some(Command::Bash { command, .. }) if command.is_empty() => {
            Dispatch::Prompt(text.trim().to_owned())
        }
        Some(command) => run(command, context).await,
        None => {
            let prompt = text.trim().to_owned();
            if prompt.is_empty() {
                Dispatch::Done
            } else {
                Dispatch::Prompt(prompt)
            }
        }
    }
}

/// Runs a parsed command.
pub async fn run(command: Command, context: &CommandContext<'_>) -> Dispatch {
    let session = context.session;
    let sink: &dyn CommandSink = context.sink;
    match command {
        Command::Settings => settings::handle(),
        Command::ScopedModels => scoped_models::handle(),
        Command::Model { search } => model::handle(session, search.as_deref(), sink).await,
        Command::Thinking { search } => thinking::handle(session, search.as_deref(), sink),
        Command::Export { path } => export::handle(
            session,
            path.as_deref(),
            context.environment.theme_name.as_deref(),
            sink,
        ),
        Command::Import { path } => import::handle(path.as_deref(), sink),
        Command::Share => share::handle(),
        Command::Bug { hint } => bug::handle(hint.as_deref()),
        Command::Copy => copy::handle(session, context.clipboard, sink).await,
        Command::Name { name } => name::handle(session, &name, sink),
        Command::Session => session::handle(session, sink),
        Command::Changelog => changelog::handle(sink),
        Command::Hotkeys => hotkeys::handle(sink),
        Command::Fork => fork::handle(session, sink),
        Command::Clone => clone::handle(session, sink),
        Command::Tree => tree::handle(session, sink),
        Command::Trust => trust::handle(),
        Command::Login { provider } => login::handle(provider.as_deref()),
        Command::Logout => login::handle_logout(),
        Command::New => new::handle(),
        Command::Compact { instructions } => {
            compact::handle(session, instructions.as_deref()).await
        }
        Command::Reload => reload::handle(session, sink),
        Command::Debug => debug::handle(
            session,
            context.environment,
            context.rendered_lines,
            &now_iso(),
            sink,
        ),
        Command::Resume => resume::handle(),
        Command::Quit => Dispatch::Quit,
        Command::ArminSaysHi => easter_eggs::armin(),
        Command::DementedElves => easter_eggs::demented_elves(),
        Command::Bash {
            command,
            exclude_from_context,
        } => Dispatch::Host(HostAction::Bash {
            command,
            exclude_from_context,
        }),
    }
}

/// The current time as the ISO string `/debug` records.
fn now_iso() -> String {
    crate::session_manager::iso_timestamp(now_ms())
}

/// Wall-clock milliseconds, which is the clock the session's timestamps use.
fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}
