// The slash commands the agent always offers, and the shape of a loaded one.
//
// `core/slash-commands.ts`. The built-in table is fixed except for one member: `/quit`'s description
// names the app, which `config.ts` derives from `package.json` at load. The original interpolates
// `APP_NAME` once, at module load, so the port takes it as an argument rather than reading the
// environment inside the table: [`builtin_slash_commands`] is the table for a given app name, and
// most callers pass [`crate::config::DEFAULT_APP_NAME`] or `PackageInfo::app_name`.
//
// The table's order is part of the contract: the interactive mode lists the built-ins in this order,
// so a port that sorts them or groups them by topic shows a menu the original never shows.

use crate::core::source_info::SourceInfo;

/// `SlashCommandSource`: who contributed a loaded slash command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlashCommandSource {
    /// An extension's registration.
    Extension,
    /// A file-based prompt template.
    Prompt,
    /// A skill, reachable as `/skill:name`.
    Skill,
}

impl SlashCommandSource {
    /// The wire spelling, which is the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SlashCommandSource::Extension => "extension",
            SlashCommandSource::Prompt => "prompt",
            SlashCommandSource::Skill => "skill",
        }
    }
}

/// One loaded slash command, `SlashCommandInfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct SlashCommandInfo {
    /// The command's name, without the leading slash.
    pub name: String,
    /// The one-line description a menu shows.
    pub description: Option<String>,
    /// Who contributed it.
    pub source: SlashCommandSource,
    /// Where it came from, for the menu's detail line.
    pub source_info: SourceInfo,
}

/// One built-in command, `BuiltinSlashCommand`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinSlashCommand {
    /// The command's name, without the leading slash.
    pub name: String,
    /// The one-line description the menu shows.
    pub description: String,
    /// The argument the command takes, shown as a hint.
    pub argument_hint: Option<String>,
}

/// One row of the built-in table: name, description, argument hint.
const BUILTIN_ROWS: &[(&str, &str, Option<&str>)] = &[
    ("settings", "Open settings menu", None),
    (
        "model",
        "Select model (opens selector UI)",
        Some("<provider/model>"),
    ),
    ("tree", "Navigate session tree (switch branches)", None),
    ("thinking", "Set thinking level", Some("<level>")),
    (
        "scoped-models",
        "Enable/disable models for Ctrl+P cycling",
        None,
    ),
    (
        "export",
        "Export session (HTML default, or specify path: .html/.jsonl)",
        None,
    ),
    (
        "import",
        "Import a JSONL session, preserving its ID and working directory",
        None,
    ),
    (
        "share",
        "Share session via a Radius artifact or a GitHub gist",
        None,
    ),
    (
        "bug",
        "Report a bug to the dpi developers",
        Some("<description>"),
    ),
    ("copy", "Copy last agent message to clipboard", None),
    ("name", "Set session display name", None),
    ("session", "Show session info and stats", None),
    ("changelog", "Show changelog entries", None),
    ("hotkeys", "Show all keyboard shortcuts", None),
    (
        "fork",
        "Create a new fork from a previous user message",
        None,
    ),
    (
        "clone",
        "Duplicate the current session at the current position",
        None,
    ),
    (
        "trust",
        "Save project trust decision for future sessions",
        None,
    ),
    (
        "login",
        "Configure provider authentication",
        Some("<provider>"),
    ),
    ("logout", "Remove provider authentication", None),
    ("new", "Start a new session", None),
    ("compact", "Manually compact the session context", None),
    ("resume", "Resume another session", None),
    (
        "reload",
        "Reload keybindings, extensions, skills, prompts, themes, and context files",
        None,
    ),
];

/// `BUILTIN_SLASH_COMMANDS`: the built-in table, with `/quit` naming `app_name`.
///
/// The original is a module-level constant because `APP_NAME` is fixed at load; a Rust value cannot
/// interpolate a runtime string, so the app name is the argument. Every other row is verbatim.
#[must_use]
pub fn builtin_slash_commands(app_name: &str) -> Vec<BuiltinSlashCommand> {
    let mut commands: Vec<BuiltinSlashCommand> = BUILTIN_ROWS
        .iter()
        .map(|(name, description, argument_hint)| BuiltinSlashCommand {
            name: (*name).to_owned(),
            description: (*description).to_owned(),
            argument_hint: argument_hint.map(str::to_owned),
        })
        .collect();
    // Last, as in the original: `/quit` closes the menu.
    commands.push(BuiltinSlashCommand {
        name: "quit".to_owned(),
        description: format!("Quit {app_name}"),
        argument_hint: None,
    });
    commands
}
