// `cli/args.ts`: the command-line parse and the help text.
//
// The parse is a single left-to-right scan with no lookahead beyond one token, and its whole
// behaviour is the order of its branches. Three consequences are easy to get wrong and are the reason
// this port keeps the original's shape instead of a table of options:
//
//   * **A flag that needs a value checks whether one is there, and falls through when it is not.**
//     `--provider` with nothing after it does not produce an error: the branch's `i + 1 <
//     args.length` fails, so the token reaches the unknown-flag branch and becomes an extension flag
//     named `provider`. `--mode`, `--name` and `--use-theme` instead report a diagnostic, because
//     their branches are written to test the value themselves.
//   * **A value is only consumed when it does not look like a flag.** `--provider --model x` sets
//     `provider` to `--model`, because that branch takes the next token unconditionally; `-p` and the
//     unknown-flag branch test for a leading `-` first. `-p` accepts `---weird` as a message, which is
//     why its test is `starts_with('-') && !starts_with("---")`.
//   * **`--` ends parsing but not classification.** Everything after it is still split into files
//     (`@`-prefixed) and messages, in order, which is what makes `dpi -p -- "- summarize"` work.
//
// ## Two shapes the port has to supply
//
// `ThinkingLevel` in the original is `dpi-agent-core`'s union, which starts at `off`; the crate's
// [`dpi_ai_core::ModelThinkingLevel`] is that same seven-member set, so the args use it rather than a
// second enum with the same members.
//
// `ExtensionFlag` and `TuiMode` are declared in `core/extensions/types.ts` and
// `core/settings-schema.ts`, both outside this port. [`ExtensionFlag`] here is the subset `printHelp`
// reads (name, kind, description, path) and [`TuiMode`] is the two-member union; a caller with its
// own flag record converts at the call site.
//
// ## Colour
//
// `printHelp` styles its headings with `chalk.bold`. `chalk` decides from `NO_COLOR`, `FORCE_COLOR`
// and whether stdout is a terminal, so the decision is a parameter here ([`ColorSupport`], the same
// vocabulary `modes/diagnostics_stderr.rs` uses) and the sequences are chalk's: `ESC[1m` … `ESC[22m`.

use std::io;

use dpi_ai_core::ModelThinkingLevel;

use crate::modes::diagnostics_stderr::ColorSupport;

/// `Mode`: how the process reports its output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Human-readable text.
    Text,
    /// One JSON object per event.
    Json,
    /// The RPC protocol on stdio.
    Rpc,
}

impl Mode {
    /// The wire spelling, which is also the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Text => "text",
            Mode::Json => "json",
            Mode::Rpc => "rpc",
        }
    }

    /// The mode a `--mode` value names, or `None` when it names none.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "text" => Some(Mode::Text),
            "json" => Some(Mode::Json),
            "rpc" => Some(Mode::Rpc),
            _ => None,
        }
    }
}

/// `TuiMode`: which renderer the interactive mode uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuiMode {
    /// The inline renderer.
    Regular,
    /// The alternate-screen renderer, which is the default.
    Fullscreen,
}

impl TuiMode {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            TuiMode::Regular => "regular",
            TuiMode::Fullscreen => "fullscreen",
        }
    }
}

/// One problem the parse found, `{ type, message }`.
///
/// The level is a two-member tag rather than the crate's [`crate::diagnostics::DiagnosticLevel`],
/// which also carries `collision`: a parse never collects two resources under one name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgsDiagnosticKind {
    /// Degraded but usable: the run continues with the value it did not accept.
    Warning,
    /// Not usable: the caller should exit.
    Error,
}

impl ArgsDiagnosticKind {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ArgsDiagnosticKind::Warning => "warning",
            ArgsDiagnosticKind::Error => "error",
        }
    }
}

/// One diagnostic the parse collected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgsDiagnostic {
    /// How serious it is.
    pub kind: ArgsDiagnosticKind,
    /// The text the CLI prints.
    pub message: String,
}

impl ArgsDiagnostic {
    /// An error.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            kind: ArgsDiagnosticKind::Error,
            message: message.into(),
        }
    }

    /// A warning.
    #[must_use]
    pub fn warning(message: impl Into<String>) -> Self {
        Self {
            kind: ArgsDiagnosticKind::Warning,
            message: message.into(),
        }
    }
}

/// An unknown flag's value: `true` when it stood alone, or the token after it.
///
/// The original's map is `Map<string, boolean | string>` and only ever stores `true`, never `false`,
/// so the boolean case is [`UnknownFlagValue::Present`] rather than a boolean that can hold one value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnknownFlagValue {
    /// The flag appeared without a value.
    Present,
    /// The token that followed it, or the text after `=`.
    Value(String),
}

/// The parsed command line, `Args`.
///
/// Every optional member is `None` when the flag was absent, which is what an `undefined` member
/// means to the original's callers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    /// `--provider`.
    pub provider: Option<String>,
    /// `--model`.
    pub model: Option<String>,
    /// `--api-key`.
    pub api_key: Option<String>,
    /// `--system-prompt`.
    pub system_prompt: Option<String>,
    /// `--append-system-prompt`, in order.
    pub append_system_prompt: Option<Vec<String>>,
    /// `--thinking`.
    pub thinking: Option<ModelThinkingLevel>,
    /// `--continue`.
    pub continue_session: Option<bool>,
    /// `--resume`.
    pub resume: Option<bool>,
    /// `--help`.
    pub help: Option<bool>,
    /// `--version`.
    pub version: Option<bool>,
    /// `--mode`.
    pub mode: Option<Mode>,
    /// `--name`.
    pub name: Option<String>,
    /// `--no-session`.
    pub no_session: Option<bool>,
    /// `--session`.
    pub session: Option<String>,
    /// `--session-id`.
    pub session_id: Option<String>,
    /// `--fork`.
    pub fork: Option<String>,
    /// `--session-dir`.
    pub session_dir: Option<String>,
    /// `--models`, split on commas and trimmed.
    pub models: Option<Vec<String>>,
    /// `--tools`, when the list is valid.
    pub tools: Option<Vec<String>>,
    /// `--exclude-tools`, split on commas and trimmed.
    pub exclude_tools: Option<Vec<String>>,
    /// `--no-tools`.
    pub no_tools: Option<bool>,
    /// `--no-builtin-tools`.
    pub no_builtin_tools: Option<bool>,
    /// `--extension`, in order.
    pub extensions: Option<Vec<String>>,
    /// `--no-extensions`.
    pub no_extensions: Option<bool>,
    /// `--no-mcp`.
    pub no_mcp: Option<bool>,
    /// `--print`.
    pub print: Option<bool>,
    /// `--export`.
    pub export: Option<String>,
    /// `--no-skills`.
    pub no_skills: Option<bool>,
    /// `--skill`, in order.
    pub skills: Option<Vec<String>>,
    /// `--prompt-template`, in order.
    pub prompt_templates: Option<Vec<String>>,
    /// `--no-prompt-templates`.
    pub no_prompt_templates: Option<bool>,
    /// `--theme`, in order.
    pub themes: Option<Vec<String>>,
    /// `--use-theme`.
    pub use_theme: Option<String>,
    /// `--no-themes`.
    pub no_themes: Option<bool>,
    /// `--no-context-files`.
    pub no_context_files: Option<bool>,
    /// `--list-models`, or the search pattern it was given.
    pub list_models: Option<ListModels>,
    /// `--offline`.
    pub offline: Option<bool>,
    /// `--tui-mode`.
    pub tui_mode: Option<TuiMode>,
    /// `--verbose`.
    pub verbose: Option<bool>,
    /// `--approve` (true) or `--no-approve` (false).
    pub project_trust_override: Option<bool>,
    /// The prompts, in the order they appeared.
    pub messages: Vec<String>,
    /// The `@`-prefixed files, without the `@`, in order.
    pub file_args: Vec<String>,
    /// Flags this parser does not know, by name and in first-seen order.
    pub unknown_flags: Vec<(String, UnknownFlagValue)>,
    /// What the parse refused or warned about, in the order it happened.
    pub diagnostics: Vec<ArgsDiagnostic>,
}

/// `Args["listModels"]`: `true` for a bare `--list-models`, or the search pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListModels {
    /// `--list-models` with nothing usable after it.
    All,
    /// `--list-models <pattern>`.
    Search(String),
}

/// `VALID_THINKING_LEVELS`, in the order the error message lists them.
pub const VALID_THINKING_LEVELS: [ModelThinkingLevel; 7] = [
    ModelThinkingLevel::Off,
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::Xhigh,
    ModelThinkingLevel::Max,
];

/// `isValidThinkingLevel`: the level a name spells, or `None` when it spells none.
///
/// A type predicate in the original; an `Option` here, because a caller that checks and then converts
/// would parse the same string twice.
#[must_use]
pub fn parse_thinking_level(level: &str) -> Option<ModelThinkingLevel> {
    match level {
        "off" => Some(ModelThinkingLevel::Off),
        "minimal" => Some(ModelThinkingLevel::Minimal),
        "low" => Some(ModelThinkingLevel::Low),
        "medium" => Some(ModelThinkingLevel::Medium),
        "high" => Some(ModelThinkingLevel::High),
        "xhigh" => Some(ModelThinkingLevel::Xhigh),
        "max" => Some(ModelThinkingLevel::Max),
        _ => None,
    }
}

/// `isValidThinkingLevel`.
#[must_use]
pub fn is_valid_thinking_level(level: &str) -> bool {
    parse_thinking_level(level).is_some()
}

/// The valid levels as `--thinking`'s error message lists them, `off, minimal, …`.
#[must_use]
pub fn thinking_level_list() -> String {
    VALID_THINKING_LEVELS
        .iter()
        .map(|level| thinking_level_name(*level))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The wire spelling of a level, as `VALID_THINKING_LEVELS.join(", ")` writes it.
#[must_use]
pub fn thinking_level_name(level: ModelThinkingLevel) -> &'static str {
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

/// `normalizeSessionName`: the trimmed name, or `None` when trimming leaves nothing.
#[must_use]
pub fn normalize_session_name(value: &str) -> Option<String> {
    let name = value.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

/// `parseArgs`: the parsed flags, the positionals and the diagnostics.
#[must_use]
pub fn parse_args(args: &[String]) -> Args {
    let mut result = Args::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--" => {
                for positional in &args[index + 1..] {
                    match positional.strip_prefix('@') {
                        Some(file) => result.file_args.push(file.to_owned()),
                        None => result.messages.push(positional.clone()),
                    }
                }
                break;
            }
            "--help" | "-h" => result.help = Some(true),
            "--version" | "-v" => result.version = Some(true),
            "--mode" => match args.get(index + 1).map(String::as_str) {
                // Only a missing value is "requires"; an empty string is consumed and then refused as
                // an invalid mode, which is what `mode.startsWith("-")` alone decides in the original.
                None => {
                    result
                        .diagnostics
                        .push(ArgsDiagnostic::error("--mode requires text, json, or rpc"));
                }
                // A flag-shaped value is not consumed, so the loop reads it again; the original's
                // `continue` leaves `i` where it was for the same reason.
                Some(next) if next.starts_with('-') => {
                    result
                        .diagnostics
                        .push(ArgsDiagnostic::error("--mode requires text, json, or rpc"));
                }
                Some(next) => {
                    index += 1;
                    match Mode::from_wire(next) {
                        Some(mode) => result.mode = Some(mode),
                        None => result.diagnostics.push(ArgsDiagnostic::error(format!(
                            "Invalid mode \"{next}\". Valid values: text, json, rpc"
                        ))),
                    }
                }
            },
            "--continue" | "-c" => result.continue_session = Some(true),
            "--resume" | "-r" => result.resume = Some(true),
            // These branches test only that a value exists; when it does not, the token falls through
            // to the unknown-flag case at the bottom, which is not the same outcome as an error.
            "--provider" if index + 1 < args.len() => {
                index += 1;
                result.provider = Some(args[index].clone());
            }
            "--model" if index + 1 < args.len() => {
                index += 1;
                result.model = Some(args[index].clone());
            }
            "--api-key" if index + 1 < args.len() => {
                index += 1;
                result.api_key = Some(args[index].clone());
            }
            "--system-prompt" if index + 1 < args.len() => {
                index += 1;
                result.system_prompt = Some(args[index].clone());
            }
            "--append-system-prompt" if index + 1 < args.len() => {
                index += 1;
                result
                    .append_system_prompt
                    .get_or_insert_with(Vec::new)
                    .push(args[index].clone());
            }
            "--name" | "-n" => {
                if index + 1 < args.len() {
                    index += 1;
                    result.name = Some(args[index].clone());
                } else {
                    result
                        .diagnostics
                        .push(ArgsDiagnostic::error("--name requires a value"));
                }
            }
            "--no-session" => result.no_session = Some(true),
            "--session" if index + 1 < args.len() => {
                index += 1;
                result.session = Some(args[index].clone());
            }
            "--session-id" if index + 1 < args.len() => {
                index += 1;
                result.session_id = Some(args[index].clone());
            }
            "--fork" if index + 1 < args.len() => {
                index += 1;
                result.fork = Some(args[index].clone());
            }
            "--session-dir" if index + 1 < args.len() => {
                index += 1;
                result.session_dir = Some(args[index].clone());
            }
            "--models" if index + 1 < args.len() => {
                index += 1;
                result.models = Some(split_list(&args[index]));
            }
            "--no-tools" | "-nt" => result.no_tools = Some(true),
            "--no-builtin-tools" | "-nbt" => result.no_builtin_tools = Some(true),
            "--tools" | "-t" if index + 1 < args.len() => {
                index += 1;
                let tools = split_list(&args[index]);
                match crate::core::sdk::get_tool_list_error(&tools) {
                    Some(error) => result
                        .diagnostics
                        .push(ArgsDiagnostic::error(format!("{arg}: {error}"))),
                    None => result.tools = Some(tools),
                }
            }
            "--exclude-tools" | "-xt" if index + 1 < args.len() => {
                index += 1;
                result.exclude_tools = Some(split_list(&args[index]));
            }
            "--thinking" if index + 1 < args.len() => {
                index += 1;
                let level = args[index].as_str();
                match parse_thinking_level(level) {
                    Some(parsed) => result.thinking = Some(parsed),
                    None => result.diagnostics.push(ArgsDiagnostic::warning(format!(
                        "Invalid thinking level \"{level}\". Valid values: {}",
                        thinking_level_list()
                    ))),
                }
            }
            "--print" | "-p" => {
                result.print = Some(true);
                // A following token is the prompt unless it is a file argument or a flag. `---x` is
                // not a flag here, which is how a prompt that begins with `--` is passed.
                if let Some(next) = args.get(index + 1)
                    && !next.starts_with('@')
                    && (!next.starts_with('-') || next.starts_with("---"))
                {
                    result.messages.push(next.clone());
                    index += 1;
                }
            }
            "--export" if index + 1 < args.len() => {
                index += 1;
                result.export = Some(args[index].clone());
            }
            "--extension" | "-e" if index + 1 < args.len() => {
                index += 1;
                result
                    .extensions
                    .get_or_insert_with(Vec::new)
                    .push(args[index].clone());
            }
            "--no-extensions" | "-ne" => result.no_extensions = Some(true),
            "--no-mcp" => result.no_mcp = Some(true),
            "--skill" if index + 1 < args.len() => {
                index += 1;
                result
                    .skills
                    .get_or_insert_with(Vec::new)
                    .push(args[index].clone());
            }
            "--prompt-template" if index + 1 < args.len() => {
                index += 1;
                result
                    .prompt_templates
                    .get_or_insert_with(Vec::new)
                    .push(args[index].clone());
            }
            "--theme" if index + 1 < args.len() => {
                index += 1;
                result
                    .themes
                    .get_or_insert_with(Vec::new)
                    .push(args[index].clone());
            }
            "--use-theme" => match args.get(index + 1) {
                Some(next) if !next.starts_with('-') => {
                    result.use_theme = Some(next.clone());
                    index += 1;
                }
                // A value that looks like a flag is left in place for this loop, so `--verbose` after
                // `--use-theme` still sets verbose.
                _ => result
                    .diagnostics
                    .push(ArgsDiagnostic::error("--use-theme requires a theme name")),
            },
            "--no-skills" | "-ns" => result.no_skills = Some(true),
            "--no-prompt-templates" | "-np" => result.no_prompt_templates = Some(true),
            "--no-themes" => result.no_themes = Some(true),
            "--no-context-files" | "-nc" => result.no_context_files = Some(true),
            "--list-models" => {
                // The search is only taken when the token is neither a flag nor a file argument.
                match args.get(index + 1) {
                    Some(next) if !next.starts_with('-') && !next.starts_with('@') => {
                        result.list_models = Some(ListModels::Search(next.clone()));
                        index += 1;
                    }
                    _ => result.list_models = Some(ListModels::All),
                }
            }
            "--tui-mode" => match args.get(index + 1).map(String::as_str) {
                Some("regular") => {
                    result.tui_mode = Some(TuiMode::Regular);
                    index += 1;
                }
                Some("fullscreen") => {
                    result.tui_mode = Some(TuiMode::Fullscreen);
                    index += 1;
                }
                None => result.diagnostics.push(ArgsDiagnostic::error(
                    "--tui-mode requires regular or fullscreen",
                )),
                Some(next) if next.starts_with('-') => result.diagnostics.push(
                    ArgsDiagnostic::error("--tui-mode requires regular or fullscreen"),
                ),
                // An invalid value is consumed, unlike a flag-like one: the original does not want to
                // read it again as a positional.
                Some(next) => {
                    let message =
                        format!("Invalid TUI mode \"{next}\". Valid values: regular, fullscreen");
                    index += 1;
                    result.diagnostics.push(ArgsDiagnostic::error(message));
                }
            },
            "--verbose" => result.verbose = Some(true),
            "--approve" | "-a" => result.project_trust_override = Some(true),
            "--no-approve" | "-na" => result.project_trust_override = Some(false),
            "--offline" => result.offline = Some(true),
            other if other.starts_with('@') => {
                result.file_args.push(other[1..].to_owned());
            }
            other if other.starts_with("--") => {
                let body = &other[2..];
                match body.find('=') {
                    Some(eq) => {
                        let (name, value) = body.split_at(eq);
                        set_unknown_flag(
                            &mut result.unknown_flags,
                            name,
                            UnknownFlagValue::Value(value[1..].to_owned()),
                        );
                    }
                    None => {
                        let value = match args.get(index + 1) {
                            Some(next) if !next.starts_with('-') && !next.starts_with('@') => {
                                index += 1;
                                UnknownFlagValue::Value(next.clone())
                            }
                            _ => UnknownFlagValue::Present,
                        };
                        set_unknown_flag(&mut result.unknown_flags, body, value);
                    }
                }
            }
            // A single-dash token this parser does not know is an error, not an extension flag: the
            // extension contract only registers long names.
            other if other.starts_with('-') => result
                .diagnostics
                .push(ArgsDiagnostic::error(format!("Unknown option: {other}"))),
            other => result.messages.push(other.to_owned()),
        }
        index += 1;
    }
    result
}

/// Adds an unknown flag, replacing an earlier value for the same name in place.
///
/// `Map.set` keeps a key's first position and overwrites its value, so `--x=1 --x` leaves one entry
/// at the position the first `--x` gave it.
fn set_unknown_flag(
    flags: &mut Vec<(String, UnknownFlagValue)>,
    name: &str,
    value: UnknownFlagValue,
) {
    match flags.iter_mut().find(|(existing, _)| existing == name) {
        Some((_, slot)) => *slot = value,
        None => flags.push((name.to_owned(), value)),
    }
}

/// Splits a comma-separated list and trims each entry: `--models` and `--tools`.
///
/// An empty entry is dropped, so `--tools " , "` is the empty list rather than two empty names.
#[must_use]
fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// One flag an extension registered, `ExtensionFlag`.
///
/// The original also carries `default`, which `printHelp` never reads, so it is absent here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionFlag {
    /// The flag's name, without the leading dashes.
    pub name: String,
    /// The line the help shows after it, when the extension wrote one.
    pub description: Option<String>,
    /// Whether the flag takes a `<value>`.
    pub kind: ExtensionFlagKind,
    /// The extension that registered it, which the help names when there is no description.
    pub extension_path: String,
}

/// `ExtensionFlag["type"]`: whether the flag takes a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionFlagKind {
    /// A `boolean` flag, which takes no value.
    Boolean,
    /// A `string` flag, which takes one.
    String,
}

/// The constants `printHelp` interpolates.
///
/// The original reads them from `config.ts` at module load. They are a parameter here so a test can
/// print a help page for a renamed app, which is what `package.json`'s `piConfig` already does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgsConfig {
    /// `APP_NAME`.
    pub app_name: String,
    /// `CONFIG_DIR_NAME`, which the export example shows.
    pub config_dir_name: String,
    /// `ENV_AGENT_DIR`, padded into the environment list.
    pub env_agent_dir: String,
    /// `ENV_SESSION_DIR`, padded into the environment list.
    pub env_session_dir: String,
}

impl ArgsConfig {
    /// The constants `PackageInfo::defaults()` implies: `dpi`, `.dpi`, `DPI_CODING_AGENT_*`.
    #[must_use]
    pub fn defaults() -> Self {
        let info = crate::config::PackageInfo::defaults();
        Self::for_package(&info)
    }

    /// The constants one package implies.
    #[must_use]
    pub fn for_package(info: &crate::config::PackageInfo) -> Self {
        Self {
            app_name: info.app_name.clone(),
            config_dir_name: info.config_dir_name.clone(),
            env_agent_dir: info.env_agent_dir(),
            env_session_dir: info.env_session_dir(),
        }
    }
}

/// `chalk.bold` at the stream's colour level.
fn bold(text: &str, color: ColorSupport) -> String {
    match color {
        ColorSupport::None => text.to_owned(),
        ColorSupport::Ansi => format!("\u{1b}[1m{text}\u{1b}[22m"),
    }
}

/// Pads to `width` columns with spaces, as `String.prototype.padEnd` does.
///
/// `padEnd` measures UTF-16 code units, and every string padded here is ASCII, so counting characters
/// gives the same answer without a UTF-16 conversion.
fn pad_end(text: &str, width: usize) -> String {
    let length = text.chars().count();
    match width.checked_sub(length) {
        Some(padding) => format!("{text}{}", " ".repeat(padding)),
        None => text.to_owned(),
    }
}

/// The `Extension CLI Flags` block, or the empty string when no extension registered one.
fn extension_flags_text(flags: &[ExtensionFlag], color: ColorSupport) -> String {
    if flags.is_empty() {
        return String::new();
    }
    let rows: Vec<String> = flags
        .iter()
        .map(|flag| {
            let value = match flag.kind {
                ExtensionFlagKind::String => " <value>",
                ExtensionFlagKind::Boolean => "",
            };
            let description = flag
                .description
                .clone()
                .unwrap_or_else(|| format!("Registered by {}", flag.extension_path));
            // `.padEnd(30) + description` with no separator: a name longer than the column runs
            // straight into its description, which is what the recorded page shows.
            format!(
                "{}{description}",
                pad_end(&format!("  --{}{value}", flag.name), 30)
            )
        })
        .collect();
    format!(
        "\n{}\n{}\n",
        bold("Extension CLI Flags:", color),
        rows.join("\n")
    )
}

/// `printHelp`: the whole help page.
///
/// A string rather than a write to stdout, so a caller decides where it goes and a test can compare
/// it; [`print_help`] is the original's own behaviour.
///
/// The four interpolations are the original's: `APP_NAME` everywhere the page names the program,
/// `CONFIG_DIR_NAME` in the export example and the agent-dir default, and the two environment
/// variable names, padded to 32 columns as `padEnd(32)` does. The headings are bolded at `color`,
/// which is the one thing `chalk` decides per stream.
#[must_use]
pub fn render_help(
    extension_flags: Option<&[ExtensionFlag]>,
    config: &ArgsConfig,
    color: ColorSupport,
) -> String {
    let blocks = match extension_flags {
        Some(flags) if !flags.is_empty() => extension_flags_text(flags, color),
        _ => String::new(),
    };
    let paint = |text: &str| bold(text, color);
    // The block sits between the header and the tail, because the original's template reads
    // `... plan-mode extension).${extensionFlagsText}\n\nExamples:`: the sentence that announces the
    // flags is the header's last line, so the list follows it directly (no blank line) and `Examples`
    // comes after it. `Blocks` carries the leading newline that separates it from that sentence.
    format!(
        "{}{blocks}{}",
        substitute(HELP_HEAD, config, &paint),
        substitute(HELP_TAIL, config, &paint)
    )
}

/// The six headings [`render_help`] bolds, in the order the page carries them.
const HELP_HEADINGS: [&str; 6] = [
    "Usage:",
    "Commands:",
    "Options:",
    "Examples:",
    "Environment Variables:",
    "Built-in Tool Names:",
];

/// The column the environment list's descriptions start at, `padEnd(32)`.
const ENV_NAME_WIDTH: usize = 32;

/// How a marker's value is written into the page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkerStyle {
    /// As written, which is what `APP_NAME` and `CONFIG_DIR_NAME` are everywhere but the title.
    Plain,
    /// Padded to [`ENV_NAME_WIDTH`], as `ENV_AGENT_DIR.padEnd(32)` does.
    Padded,
    /// Bolded, as `chalk.bold(APP_NAME)` is on the page's first line.
    Bold,
}

/// Replaces the markers, then bolds each heading.
///
/// One scan for the markers rather than five `replace` calls, because the app name appears 34 times
/// and a chain of replacements would rewrite the whole page five times. `%TITLE%` is the one marker
/// the page bolds, because the original writes `chalk.bold(APP_NAME)` for the first line only.
fn substitute(template: &str, config: &ArgsConfig, bold: &dyn Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(template.len() + 64);
    let mut rest = template;
    while let Some(index) = rest.find('%') {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        // The third member says how the value is written: plain, padded to the environment column, or
        // bolded.
        let replacements = [
            ("%TITLE%", config.app_name.as_str(), MarkerStyle::Bold),
            ("%APP%", config.app_name.as_str(), MarkerStyle::Plain),
            (
                "%CONFIG_DIR%",
                config.config_dir_name.as_str(),
                MarkerStyle::Plain,
            ),
            (
                "%ENV_AGENT_DIR%",
                config.env_agent_dir.as_str(),
                MarkerStyle::Padded,
            ),
            (
                "%ENV_SESSION_DIR%",
                config.env_session_dir.as_str(),
                MarkerStyle::Padded,
            ),
        ];
        match replacements
            .iter()
            .find(|(marker, _, _)| rest.starts_with(marker))
        {
            Some((marker, value, style)) => {
                match style {
                    MarkerStyle::Plain => out.push_str(value),
                    MarkerStyle::Padded => out.push_str(&pad_end(value, ENV_NAME_WIDTH)),
                    MarkerStyle::Bold => out.push_str(&bold(value)),
                }
                rest = &rest[marker.len()..];
            }
            // Not a marker: the `%` is literal text, which is what a future edit of the page that
            // adds a percent sign needs.
            None => {
                out.push('%');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    for heading in HELP_HEADINGS {
        // Each heading occurs once and every one occurs, so the check is the whole guard: a heading
        // that was removed from the page should not make this replace a different occurrence.
        if let Some(index) = out.find(heading) {
            let painted = bold(heading);
            out.replace_range(index..index + heading.len(), &painted);
        }
    }
    out
}

/// The page up to and including the `Extensions can register …` line.
///
/// The original writes one template literal. It is split where the extension-flag block goes, because
/// that block is the only part whose text depends on what the extensions registered. The four
/// interpolations are `%APP%`, `%CONFIG_DIR%`, `%ENV_AGENT_DIR%` and `%ENV_SESSION_DIR%`; the `%` is
/// safe as a marker because the page contains no other one, which a test asserts.
const HELP_HEAD: &str = r#"%TITLE% - AI coding assistant with read, bash, edit, write tools

Usage:
  %APP% [options] [--] [@files...] [messages...]

Commands:
  %APP% install <source> [-l]     Install extension source and add to settings
  %APP% remove <source> [-l]      Remove extension source from settings
  %APP% uninstall <source> [-l]   Alias for remove
  %APP% update [source|self|dpi]   Update dpi, extensions, or model catalogs
  %APP% list                      List installed extensions from settings
  %APP% config [-l]               Open TUI to enable/disable package resources (Tab switches scope)
  %APP% auth <command>            Log in or out, print credentials, or check provider readiness
  %APP% mcp <command>             Manage MCP servers
  %APP% <command> --help          Show help for install/remove/uninstall/update/list/config/auth/mcp

Options:
  --provider <name>              Provider to search for --model (requires --model)
  --model <pattern>              Model pattern or ID (supports "provider/id" and optional ":<thinking>")
  --api-key <key>                API key (defaults to env vars)
  --system-prompt <text>         System prompt (default: coding assistant prompt)
  --append-system-prompt <text>  Append text or file contents to the system prompt (can be used multiple times)
  --mode <mode>                  Output mode: text (default), json, or rpc
  --print, -p                    Non-interactive mode: process prompt and exit
  --continue, -c                 Continue the most recent session for the current directory
  --resume, -r                   Pick a session to resume
  --session <path|id>            Open a session by file path or full/partial ID
  --session-id <id>              Use the current directory's existing session with the ID, creating it otherwise
  --fork <path|id>               Fork a session by file path or full/partial ID into the current directory
  --session-dir <dir>            Directory for session storage and lookup
  --no-session                   Don't save session (ephemeral)
  --name, -n <name>              Set session display name
  --models <patterns>            Comma-separated model patterns for Ctrl+P cycling
                                 Supports globs (anthropic/*, *sonnet*) and fuzzy matching
  --no-tools, -nt                Disable all tools by default (built-in and extension)
  --no-builtin-tools, -nbt       Disable built-in tools by default but keep extension/custom tools enabled
  --tools, -t <tools>            Comma-separated allowlist of tool names or patterns (*) to enable
                                 Keeps MCP tools unless an entry starts with mcp__
                                 Only +name/-name entries add to or remove from the defaults
  --exclude-tools, -xt <tools>   Comma-separated denylist of tool names or patterns (*) to disable
                                 Applies to all tools, MCP tools included
  --thinking <level>             Set thinking level: off, minimal, low, medium, high, xhigh, max
  --extension, -e <path>         Load an extension file or builtin:<name> (can be used multiple times)
  --no-extensions, -ne           Disable extension discovery and built-in extensions (explicit -e paths still work)
  --no-mcp                       Disable built-in MCP support: no servers connect and no MCP tools
  --skill <path>                 Load a skill file or directory (can be used multiple times)
  --no-skills, -ns               Disable skills discovery and loading
  --prompt-template <path>       Load a prompt template file or directory (can be used multiple times)
  --no-prompt-templates, -np     Disable prompt template discovery and loading
  --theme <path>                 Load a theme file or directory (can be used multiple times)
  --use-theme <name[/name]>      Set the initial interactive theme for this run
  --no-themes                    Disable theme discovery and loading
  --no-context-files, -nc        Disable AGENTS.md and CLAUDE.md discovery and loading
  --export <file> [output]       Export session file to HTML and exit
  --list-models [search]         List available models (with optional fuzzy search)
  --verbose                      Force verbose startup (overrides quietStartup setting)
  --tui-mode <mode>              TUI mode: fullscreen (default) or regular
  --approve, -a                  Trust project-local files for this run
  --no-approve, -na              Ignore project-local files for this run
  --offline                      Disable startup network operations (same as DPI_OFFLINE=1)
  --                             End option parsing; treat remaining arguments as messages/files
  --help, -h                     Show this help
  --version, -v                  Show version number

Extensions can register additional flags (e.g., --plan from plan-mode extension)."#;

/// The page from the extension-flag block onward: `Examples`, the environment list and the tools.
const HELP_TAIL: &str = r#"

Examples:
  # Print a provider API key for an external client
  %APP% auth print-api-key --provider openai

  # Print an OAuth bearer token for an external client (refreshes if expired)
  %APP% auth print-bearer-token --provider openai-codex

  # Interactive mode
  %APP%

  # Interactive mode with initial prompt
  %APP% "List all .ts files in src/"

  # Include files in initial message
  %APP% @prompt.md @image.png "What color is the sky?"

  # Non-interactive mode (process and exit)
  %APP% -p "List all .ts files in src/"

  # Prompt beginning with a dash
  %APP% -p -- "- Summarize these points"

  # Multiple messages (interactive)
  %APP% "Read package.json" "What dependencies do we have?"

  # Continue previous session
  %APP% --continue "What did we discuss?"

  # Start a named session
  %APP% --name "Refactor auth module"

  # Use different model
  %APP% --provider openai --model gpt-4o-mini "Help me refactor this code"

  # Use model with provider prefix (no --provider needed)
  %APP% --model openai/gpt-4o "Help me refactor this code"

  # Use model with thinking level shorthand
  %APP% --model sonnet:high "Solve this complex problem"

  # Limit model cycling to specific models
  %APP% --models claude-sonnet,claude-haiku,gpt-4o

  # Limit to a specific provider with glob pattern
  %APP% --models "github-copilot/*"

  # Cycle models with fixed thinking levels
  %APP% --models sonnet:high,haiku:low

  # Start with a specific thinking level
  %APP% --thinking high "Solve this complex problem"

  # Read-only mode (no file modifications possible)
  %APP% --tools read,grep,find,ls -p "Review the code in src/"

  # Add codemode to the default tools
  %APP% --tools +codemode

  # Codemode with only the tools of one MCP server
  %APP% --tools read,bash,codemode,'mcp__radius__*'

  # Disable one tool while keeping the rest available
  %APP% --exclude-tools ask_question

  # Export a session file to HTML
  %APP% --export ~/%CONFIG_DIR%/agent/sessions/--path--/session.jsonl
  %APP% --export session.jsonl output.html

Environment Variables:
  ANTHROPIC_AUTH_TOKEN             - Anthropic bearer auth token
  ANTHROPIC_API_KEY                - Anthropic Claude API key
  ANTHROPIC_OAUTH_TOKEN            - Anthropic OAuth token (alternative to API key)
  ANT_LING_API_KEY                 - Ant Ling API key
  OPENAI_API_KEY                   - OpenAI GPT API key
  AZURE_OPENAI_API_KEY             - Azure OpenAI API key
  AZURE_OPENAI_BASE_URL            - Azure OpenAI/Cognitive Services base URL (e.g. https://{resource}.openai.azure.com)
  AZURE_OPENAI_RESOURCE_NAME       - Azure OpenAI resource name (alternative to base URL)
  AZURE_OPENAI_API_VERSION         - Azure OpenAI API version (default: v1)
  AZURE_OPENAI_DEPLOYMENT_NAME_MAP - Azure OpenAI model=deployment map (comma-separated)
  DEEPSEEK_API_KEY                 - DeepSeek API key
  NVIDIA_API_KEY                   - NVIDIA NIM API key
  GEMINI_API_KEY                   - Google Gemini API key
  GROQ_API_KEY                     - Groq API key
  CEREBRAS_API_KEY                 - Cerebras API key
  XAI_API_KEY                      - xAI Grok API key
  FIREWORKS_API_KEY                - Fireworks API key
  TOGETHER_API_KEY                 - Together AI API key
  BASETEN_API_KEY                  - Baseten API key
  OPENROUTER_API_KEY               - OpenRouter API key
  AI_GATEWAY_API_KEY               - Vercel AI Gateway API key
  ZAI_API_KEY                      - ZAI Coding Plan API key (Global)
  ZAI_CODING_CN_API_KEY            - ZAI Coding Plan API key (China)
  MISTRAL_API_KEY                  - Mistral API key
  MINIMAX_API_KEY                  - MiniMax API key
  MOONSHOT_API_KEY                 - Moonshot AI API key
  OPENCODE_API_KEY                 - OpenCode Zen/OpenCode Go API key
  KIMI_API_KEY                     - Kimi For Coding API key
  META_API_KEY                     - Meta Model API key
  CLOUDFLARE_API_KEY               - Cloudflare API token (Workers AI and AI Gateway)
  CLOUDFLARE_ACCOUNT_ID            - Cloudflare account id (required for both)
  CLOUDFLARE_GATEWAY_ID            - Cloudflare AI Gateway slug (required for AI Gateway)
  QWEN_TOKEN_PLAN_TEAM_API_KEY     - Qwen Token Plan Team API key (international region)
  QWEN_TOKEN_PLAN_TEAM_CN_API_KEY  - Qwen Token Plan Team API key (China region)
  QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY - Qwen Token Plan Individual API key (international region)
  QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY - Qwen Token Plan Individual API key (China region)
  XIAOMI_API_KEY                   - Xiaomi MiMo API key (api.xiaomimimo.com billing)
  XIAOMI_TOKEN_PLAN_CN_API_KEY     - Xiaomi MiMo Token Plan API key (China region)
  XIAOMI_TOKEN_PLAN_AMS_API_KEY    - Xiaomi MiMo Token Plan API key (Amsterdam region)
  XIAOMI_TOKEN_PLAN_SGP_API_KEY    - Xiaomi MiMo Token Plan API key (Singapore region)
  AWS_PROFILE                      - AWS profile for Amazon Bedrock
  AWS_ACCESS_KEY_ID                - AWS access key for Amazon Bedrock
  AWS_SECRET_ACCESS_KEY            - AWS secret key for Amazon Bedrock
  AWS_BEARER_TOKEN_BEDROCK         - Bedrock API key (bearer token)
  AWS_REGION                       - AWS region for Amazon Bedrock (e.g., us-east-1)
  %ENV_AGENT_DIR% - Config directory (default: ~/%CONFIG_DIR%/agent)
  %ENV_SESSION_DIR% - Session storage directory (overridden by --session-dir)
  DPI_PACKAGE_DIR                   - Override package directory (for Nix/Guix store paths)
  DPI_OFFLINE                       - Disable startup network operations when set to 1/true/yes
  DPI_SELF_UPDATE_COMMAND           - Command dpi update runs to update dpi itself ({packageName}, {version}, {installSpec})
  DPI_SHARE_VIEWER_URL              - Base URL for /share command (default: https://pi.dev/session/)

Built-in Tool Names:
  read       - Read file contents
  bash       - Execute bash commands
  powershell - Execute PowerShell commands on Windows
  edit       - Edit files with find/replace
  write      - Write files (creates/overwrites)
  grep       - Search file contents (read-only, off by default)
  find       - Find files by glob pattern (read-only, off by default)
  ls         - List directory contents (read-only, off by default)
"#;

/// `printHelp`: writes the help page to stdout, as `console.log` does.
///
/// `console.log` appends a newline, so the page is written with one even though the recorded text
/// already ends in `\n`: the original prints a blank line after the last section.
pub fn print_help(
    extension_flags: Option<&[ExtensionFlag]>,
    config: &ArgsConfig,
    color: ColorSupport,
) -> io::Result<()> {
    let page = render_help(extension_flags, config, color);
    crate::output_guard::write_stdout(&format!("{page}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(argv: &[&str]) -> Vec<String> {
        argv.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_flag_that_needs_a_value_falls_through_to_the_unknown_flags() {
        let args = parse_args(&names(&["--provider"]));
        assert_eq!(args.provider, None);
        assert_eq!(
            args.unknown_flags,
            vec![("provider".to_owned(), UnknownFlagValue::Present)]
        );
        assert!(args.diagnostics.is_empty());
    }

    #[test]
    fn a_consuming_branch_takes_a_flag_shaped_value() {
        // `--provider --model x` sets the provider to `--model`, and `x` becomes a message.
        let args = parse_args(&names(&["--provider", "--model", "x"]));
        assert_eq!(args.provider.as_deref(), Some("--model"));
        assert_eq!(args.model, None);
        assert_eq!(args.messages, vec!["x".to_owned()]);
    }

    #[test]
    fn a_double_dash_still_classifies_its_tokens() {
        let args = parse_args(&names(&["--", "@a.png", "-x", "hello"]));
        assert_eq!(args.file_args, vec!["a.png".to_owned()]);
        assert_eq!(args.messages, vec!["-x".to_owned(), "hello".to_owned()]);
        assert!(args.diagnostics.is_empty());
    }

    #[test]
    fn an_unknown_flag_keeps_its_first_position() {
        let args = parse_args(&names(&["--a=1", "--b", "--a"]));
        assert_eq!(
            args.unknown_flags,
            vec![
                ("a".to_owned(), UnknownFlagValue::Present),
                ("b".to_owned(), UnknownFlagValue::Present),
            ]
        );
    }

    #[test]
    fn the_help_page_pads_the_extension_rows() {
        let config = ArgsConfig::defaults();
        let page = render_help(None, &config, ColorSupport::None);
        assert!(page.starts_with("dpi - AI coding assistant"));
        assert!(page.contains("  --models <patterns>            Comma-separated model patterns"));
        assert_eq!(extension_flags_text(&[], ColorSupport::None), "");
    }

    #[test]
    fn a_long_extension_name_is_not_truncated_by_the_padding() {
        let flag = ExtensionFlag {
            name: "a-very-long-extension-flag-name".to_owned(),
            description: None,
            kind: ExtensionFlagKind::String,
            extension_path: "/ext/long.ts".to_owned(),
        };
        let text = extension_flags_text(&[flag], ColorSupport::None);
        assert!(
            text.contains("  --a-very-long-extension-flag-name <value>Registered by /ext/long.ts")
        );
    }

    #[test]
    fn the_help_page_bolds_each_heading_at_the_streams_colour_level() {
        let config = ArgsConfig::defaults();
        let plain = render_help(None, &config, ColorSupport::None);
        let colored = render_help(None, &config, ColorSupport::Ansi);
        assert_eq!(
            colored.replace("\u{1b}[1m", "").replace("\u{1b}[22m", ""),
            plain
        );
        // Six section headings plus the title line.
        assert_eq!(colored.matches("\u{1b}[1m").count(), 7);
    }

    #[test]
    fn the_page_uses_no_percent_sign_but_the_markers() {
        // `substitute` treats any other `%` as literal text, so this holds either way; the assertion
        // is that the two recorded constants do not accidentally contain a marker-shaped sequence.
        let config = ArgsConfig::defaults();
        let page = render_help(None, &config, ColorSupport::None);
        assert!(!page.contains('%'));
    }
}
