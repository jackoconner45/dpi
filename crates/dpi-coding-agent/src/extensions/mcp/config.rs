// MCP server configuration: the global and the project `mcp.json`, and the edits `/mcp` saves.
//
// `extensions/mcp/config.ts`. Servers come from `mcp.json` in the agent directory and, for a trusted
// project, from `<project>/.dpi/mcp.json`. Both use the `mcpServers` shape dpi-mcp models; the entry
// validation (and dpi's own `exposure`, `toolExposure` and `auth` fields) is
// [`crate::mcp_servers`], so this module is about the two files and which entry wins.
//
// A project entry without `command`, `url` or `type` is an *override*: it changes only `enabled`,
// `exposure` and `toolExposure` of the global server of the same name, and keeps the rest, including
// credentials the project could not set itself (`auth` is refused outright in a project file).
//
// ## Discovery takes its directories as arguments
//
// The original calls `join(options.agentDir, "mcp.json")` and `join(options.cwd, ...)`; both are
// already parameters, and the port keeps them required rather than reading the process's cwd, so a
// caller decides which project a config belongs to and a test needs no `chdir`.
//
// ## Key order
//
// Entries are [`dpi_ai_core::JsonObject`]s, not maps: an entry read from a file is written back by
// [`update_mcp_server_config`] and [`add_mcp_server_config`], and a rewrite that reordered its keys
// would churn a user's file. The same reason decides why the spread that builds an override
// (`{ ...base.config, ...value }`) is an ordered insert: an overridden key keeps the position the
// global file gave it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use dpi_ai_core::{JsonObject, JsonValue};
use dpi_mcp::{is_mcp_server_override, mcp_namespace};
use serde_json::Value as WireValue;

// Re-exported as `extensions/mcp/config.ts` re-exports them, so a caller reaching MCP through the
// extension does not also have to name `crate::mcp_servers`.
use crate::mcp_servers::validate_mcp_server_config;
pub use crate::mcp_servers::{McpExposure, McpServerConfig, get_mcp_tool_exposure};
use crate::trust_manager::CONFIG_DIR_NAME;

/// Where an entry came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpConfigScope {
    /// The `mcp.json` in the agent directory.
    Global,
    /// The project's `.dpi/mcp.json`, which is only read for a trusted project.
    Project,
    /// A server an extension registered, which no file defines.
    Extension,
}

impl McpConfigScope {
    /// The scope's name, as an entry reports it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            McpConfigScope::Global => "global",
            McpConfigScope::Project => "project",
            McpConfigScope::Extension => "extension",
        }
    }
}

/// One configured server.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServerEntry {
    /// The name its tools are namespaced under.
    pub name: String,
    /// The validated entry.
    pub config: McpServerConfig,
    /// The config file that defined it, or the extension that registered it.
    pub source: String,
    /// Which kind of source that is.
    pub scope: Option<McpConfigScope>,
    /// The project `mcp.json` that overrides this global server's settings, when one does.
    pub overridden_by: Option<String>,
}

/// The result of reading the config files, including the errors of the entries that were refused.
///
/// A refused entry never fails the load: the other servers still work, which is why the errors are a
/// list a caller shows rather than a `Result`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoadedMcpConfig {
    /// The servers, in the order the files defined them.
    pub servers: Vec<McpServerEntry>,
    /// The top-level `autoEnableCodemode`, when a file set it. A project value overrides a global
    /// one, and the caller's default is `true`.
    pub auto_enable_codemode: Option<bool>,
    /// One message per refused entry, prefixed with the file it came from.
    pub errors: Vec<String>,
    /// The project `mcp.json` that was read, which `/mcp` saves project overrides to.
    pub project_config: Option<String>,
}

/// What [`load_mcp_config`] needs to find the files.
#[derive(Clone, Debug)]
pub struct McpConfigLoadOptions {
    /// The agent directory, holding the global `mcp.json`.
    pub agent_dir: PathBuf,
    /// The project directory, whose `.dpi/mcp.json` is read when the project is trusted.
    pub cwd: PathBuf,
    /// Whether the project is trusted. An untrusted project's file is not read at all.
    pub project_trusted: bool,
}

/// The settings `/mcp` changes. An absent field is left as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct McpServerConfigPatch {
    /// Whether the server is enabled.
    pub enabled: Option<bool>,
    /// How its tools reach the model.
    pub exposure: Option<McpExposure>,
}

/// Why an edit to an `mcp.json` failed.
///
/// A failed `JSON.parse` is reported as [`McpConfigEditError::Parse`], whose message is
/// `serde_json`'s where the original's is V8's: the decision (refused) and the path are the same, the
/// wording of a syntax error is the engine's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpConfigEditError {
    /// The file is not an object with an object `mcpServers`.
    NotAServerMap { path: PathBuf },
    /// The file could not be parsed.
    Parse { path: PathBuf, message: String },
    /// The file could not be read or written.
    Io { path: PathBuf, message: String },
    /// A patch named a server the file does not define.
    MissingServer { path: PathBuf, name: String },
}

impl std::fmt::Display for McpConfigEditError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            McpConfigEditError::NotAServerMap { path } => write!(
                formatter,
                "{}: expected an object with an \"mcpServers\" object",
                path.display()
            ),
            McpConfigEditError::Parse { path, message } => {
                write!(formatter, "{}: {message}", path.display())
            }
            McpConfigEditError::Io { path, message } => {
                write!(formatter, "{}: {message}", path.display())
            }
            McpConfigEditError::MissingServer { path, name } => {
                write!(
                    formatter,
                    "{} does not define MCP server \"{name}\"",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for McpConfigEditError {}

/// The entry keys a project override may set, in the order the original's error lists them.
const OVERRIDE_KEYS: [&str; 3] = ["enabled", "exposure", "toolExposure"];

/// Loads the global and, when the project is trusted, the project configuration.
///
/// Disabled servers stay in the result with `enabled: false`, so a caller can turn them back on.
#[must_use]
pub fn load_mcp_config(options: &McpConfigLoadOptions) -> LoadedMcpConfig {
    let mut state = LoadState::default();
    read_config_file(
        &options.agent_dir.join("mcp.json"),
        McpConfigScope::Global,
        &mut state,
    );
    let project_config = options
        .project_trusted
        .then(|| options.cwd.join(CONFIG_DIR_NAME).join("mcp.json"));
    if let Some(path) = &project_config {
        read_config_file(path, McpConfigScope::Project, &mut state);
    }
    LoadedMcpConfig {
        servers: state.servers,
        auto_enable_codemode: state.auto_enable_codemode,
        errors: state.errors,
        project_config: project_config.map(|path| path.to_string_lossy().into_owned()),
    }
}

/// What the two files have produced so far, in the order they were read.
#[derive(Default)]
struct LoadState {
    servers: Vec<McpServerEntry>,
    auto_enable_codemode: Option<bool>,
    errors: Vec<String>,
}

impl LoadState {
    /// The index of an entry by name.
    fn position(&self, name: &str) -> Option<usize> {
        self.servers.iter().position(|entry| entry.name == name)
    }
}

/// Reads one config file into `state`, or records why it could not be read.
///
/// A file that is not JSON reports the parser's own message where the original reports V8's
/// (`Expected property name or '}' in JSON at position 2`); the decision - refused, with the file
/// named - and every other message are the original's. A syntax error's wording comes from the
/// engine, and reproducing it would mean reimplementing V8's parser.
fn read_config_file(path: &Path, scope: McpConfigScope, state: &mut LoadState) {
    if !path.exists() {
        return;
    }
    let text = match read_text(path) {
        Ok(text) => text,
        Err(error) => {
            state.errors.push(format!("{}: {error}", path.display()));
            return;
        }
    };
    let parsed = match JsonValue::parse(&text) {
        Ok(parsed) => parsed,
        Err(error) => {
            state.errors.push(format!("{}: {error}", path.display()));
            return;
        }
    };
    let Some(parsed) = parsed.as_object() else {
        state.errors.push(not_a_server_map(path));
        return;
    };
    let servers = match parsed.get("mcpServers") {
        None => None,
        Some(value) => match value.as_object() {
            Some(servers) => Some(servers),
            None => {
                state.errors.push(not_a_server_map(path));
                return;
            }
        },
    };
    match parsed.get("autoEnableCodemode") {
        Some(JsonValue::Bool(flag)) => state.auto_enable_codemode = Some(*flag),
        Some(_) => state.errors.push(format!(
            "{}: autoEnableCodemode must be a boolean",
            path.display()
        )),
        None => {}
    }
    let Some(servers) = servers else {
        return;
    };
    for (name, value) in servers.iter() {
        add_entry(path, scope, name, value, state);
    }
}

/// Adds or overrides one entry of an `mcpServers` object.
fn add_entry(
    path: &Path,
    scope: McpConfigScope,
    name: &str,
    value: &JsonValue,
    state: &mut LoadState,
) {
    let location = path.display();
    if scope == McpConfigScope::Project && is_override(value) {
        let Some(index) = state.position(name) else {
            state.errors.push(format!(
                "{location}: server \"{name}\" needs \"command\" or \"url\", or a global server to \
                 override"
            ));
            return;
        };
        let override_object = value.as_object().expect("checked by is_override");
        let extra: Vec<&str> = override_object
            .keys()
            .filter(|key| !OVERRIDE_KEYS.contains(key))
            .collect();
        if !extra.is_empty() {
            state.errors.push(format!(
                "{location}: server \"{name}\": an override can only set {}",
                OVERRIDE_KEYS.join(", ")
            ));
            return;
        }
        let base = &state.servers[index];
        let mut merged = base.config.as_object().clone();
        for (key, inner) in override_object.iter() {
            merged.insert(key, inner.clone());
        }
        match validate_mcp_server_config(name, &JsonValue::Object(merged)) {
            Ok(config) => {
                let entry = &mut state.servers[index];
                entry.config = config;
                entry.overridden_by = Some(path.to_string_lossy().into_owned());
            }
            Err(error) => state.errors.push(format!("{location}: {error}")),
        }
        return;
    }
    let config = match validate_mcp_server_config(name, value) {
        Ok(config) => config,
        Err(error) => {
            state.errors.push(format!("{location}: {error}"));
            return;
        }
    };
    // Names differing only in `-` and `_` would share a namespace, so the tools of one server would
    // shadow the other's.
    if let Some(clash) = state
        .servers
        .iter()
        .find(|entry| entry.name != name && mcp_namespace(&entry.name) == mcp_namespace(name))
    {
        state.errors.push(format!(
            "{location}: server \"{name}\" conflicts with \"{}\"",
            clash.name
        ));
        return;
    }
    // A project file must not decide where a credential goes: `auth` sends a dpi provider's token to
    // the server's URL, and that is the trusted global file's call. Only an HTTP entry has a URL to
    // send it to, which is why the original tests `"url" in config` rather than the field alone.
    if scope == McpConfigScope::Project
        && matches!(config, McpServerConfig::Http(_))
        && config.auth_provider().is_some()
    {
        state.errors.push(format!(
            "{location}: server \"{name}\": auth is only allowed in the global mcp.json"
        ));
        return;
    }
    let entry = McpServerEntry {
        name: name.to_string(),
        config,
        source: path.to_string_lossy().into_owned(),
        scope: Some(scope),
        overridden_by: None,
    };
    match state.position(name) {
        Some(index) => state.servers[index] = entry,
        None => state.servers.push(entry),
    }
}

/// Whether an entry is an override rather than a definition, as dpi-mcp decides it.
fn is_override(value: &JsonValue) -> bool {
    match value.as_object() {
        Some(entry) => is_mcp_server_override(
            as_wire(entry)
                .as_object()
                .expect("an object converts to an object"),
        ),
        None => false,
    }
}

/// The entry as dpi-mcp's own JSON type, for the predicates it owns.
fn as_wire(entry: &JsonObject) -> WireValue {
    WireValue::from(JsonValue::Object(entry.clone()))
}

/// The message a file that is not an `mcpServers` object reports.
fn not_a_server_map(path: &Path) -> String {
    format!(
        "{}: expected an object with an \"mcpServers\" object",
        path.display()
    )
}

/// Reads a config file, dropping a leading byte-order mark.
fn read_text(path: &Path) -> io::Result<String> {
    let text = fs::read_to_string(path)?;
    Ok(text
        .strip_prefix('\u{feff}')
        .map(str::to_owned)
        .unwrap_or(text))
}

/// Changes one server's settings in the `mcp.json` that defines or overrides it.
///
/// With `override`, a missing entry is added as an override, which is how `/mcp` turns a global server
/// off in one project. An override keeps a setting's default value where the default is asked for,
/// because an override replaces the global server's fields rather than sitting beside them.
///
/// # Errors
///
/// Returns [`McpConfigEditError`] when the file cannot be read, parsed or written, or does not define
/// the server.
pub fn update_mcp_server_config(
    path: &Path,
    name: &str,
    patch: &McpServerConfigPatch,
    as_override: bool,
) -> Result<(), McpConfigEditError> {
    edit_mcp_servers(path, &mut |servers| {
        if servers.get(name).is_none() && as_override {
            servers.insert(name, JsonObject::new());
        }
        let Some(server) = servers.get(name).and_then(JsonValue::as_object).cloned() else {
            return Err(McpConfigEditError::MissingServer {
                path: path.to_path_buf(),
                name: name.to_string(),
            });
        };
        let keep_defaults = is_override(&JsonValue::Object(server.clone()));
        let mut edited = server;
        if let Some(enabled) = patch.enabled {
            // `enabled: true` is the default, so it is the key that is removed rather than written.
            if enabled && !keep_defaults {
                edited.remove("enabled");
            } else {
                edited.insert("enabled", enabled);
            }
        }
        if let Some(exposure) = patch.exposure {
            if exposure == McpExposure::Codemode && !keep_defaults {
                edited.remove("exposure");
            } else {
                edited.insert("exposure", exposure.as_str());
            }
        }
        servers.insert(name, edited);
        Ok(true)
    })
}

/// Adds a server to an `mcp.json`, creating the file when it is missing.
///
/// Returns whether an entry of that name was replaced.
///
/// # Errors
///
/// Returns [`McpConfigEditError`] when the file cannot be read, parsed or written.
pub fn add_mcp_server_config(
    path: &Path,
    name: &str,
    config: &McpServerConfig,
) -> Result<bool, McpConfigEditError> {
    let mut replaced = false;
    edit_mcp_servers(path, &mut |servers| {
        replaced = servers.get(name).is_some();
        servers.insert(name, config.as_object().clone());
        Ok(true)
    })?;
    Ok(replaced)
}

/// Removes a server from an `mcp.json`. Returns `false` when the file does not define it.
///
/// # Errors
///
/// Returns [`McpConfigEditError`] when the file cannot be read, parsed or written.
pub fn remove_mcp_server_config(path: &Path, name: &str) -> Result<bool, McpConfigEditError> {
    if !path.exists() {
        return Ok(false);
    }
    let mut removed = false;
    edit_mcp_servers(path, &mut |servers| {
        if servers.remove(name).is_none() {
            return Ok(false);
        }
        removed = true;
        Ok(true)
    })?;
    Ok(removed)
}

/// Reads an `mcp.json` - an empty config when it is missing - lets `edit` change its `mcpServers`, and
/// writes it back with the indentation it had when `edit` returns `true`.
///
/// Everything else in the file is kept, in its order, because the value is edited as JSON rather than
/// round-tripped through a typed model. The edited servers are written back by this function, so an
/// edit that creates `mcpServers` in a file that had none does not have to remember to.
fn edit_mcp_servers(
    path: &Path,
    edit: &mut dyn FnMut(&mut JsonObject) -> Result<bool, McpConfigEditError>,
) -> Result<(), McpConfigEditError> {
    let text = if path.exists() {
        Some(read_text(path).map_err(|error| McpConfigEditError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?)
    } else {
        None
    };
    let mut parsed = match &text {
        None => JsonObject::new(),
        Some(text) => match JsonValue::parse(text) {
            Ok(JsonValue::Object(parsed)) => parsed,
            Ok(_) => {
                return Err(McpConfigEditError::NotAServerMap {
                    path: path.to_path_buf(),
                });
            }
            Err(error) => {
                return Err(McpConfigEditError::Parse {
                    path: path.to_path_buf(),
                    message: error.to_string(),
                });
            }
        },
    };
    let mut servers = match parsed.get("mcpServers") {
        None => JsonObject::new(),
        Some(JsonValue::Object(servers)) => servers.clone(),
        Some(_) => {
            return Err(McpConfigEditError::NotAServerMap {
                path: path.to_path_buf(),
            });
        }
    };
    if !edit(&mut servers)? {
        return Ok(());
    }
    parsed.insert("mcpServers", JsonValue::Object(servers));
    let indent = text
        .as_deref()
        .and_then(detected_indent)
        .unwrap_or_else(|| "  ".to_string());
    write_config(path, &parsed, &indent)
}

/// Writes an `mcp.json`, creating its directory, with a trailing newline as the original does.
fn write_config(path: &Path, parsed: &JsonObject, indent: &str) -> Result<(), McpConfigEditError> {
    let io_error = |error: io::Error| McpConfigEditError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_error)?;
    }
    let mut text = stringify_indented(&JsonValue::Object(parsed.clone()), indent);
    text.push('\n');
    fs::write(path, text).map_err(io_error)
}

/// The indentation a file uses: the leading whitespace of its first indented line.
///
/// `^([ \t]+)\S` in the original with the `m` flag: the first line that starts with whitespace and
/// then a character that is not whitespace. A trailing `\r` of a CRLF file is whitespace to that
/// expression, so a line holding nothing but `\r` is skipped. A file with no such line is written
/// with two spaces.
fn detected_indent(text: &str) -> Option<String> {
    for line in text.split('\n') {
        let indent: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let rest = &line[indent.len()..];
        if !indent.is_empty() && rest.chars().next().is_some_and(|c| !c.is_whitespace()) {
            return Some(indent);
        }
    }
    None
}

/// `JSON.stringify(value, null, indent)`.
///
/// [`dpi_ai_core::json_pretty`] writes two spaces, which is the default here; a file indented with
/// tabs or four spaces keeps its own, so this takes the indent as a string. Scalars and empty
/// containers are the compact writer's output, exactly as that printer's are.
///
/// The indent is cut to ten characters, which is what `JSON.stringify` does with a longer `space`
/// string: a file indented with twelve spaces is rewritten with ten, as the original rewrites it.
fn stringify_indented(value: &JsonValue, indent: &str) -> String {
    let indent: String = indent.chars().take(10).collect();
    let mut out = String::new();
    write_indented(value, &indent, 0, &mut out);
    out
}

fn write_indented(value: &JsonValue, indent: &str, depth: usize, out: &mut String) {
    match value {
        JsonValue::Array(items) if !items.is_empty() => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(indent, depth + 1, out);
                write_indented(item, indent, depth + 1, out);
            }
            newline(indent, depth, out);
            out.push(']');
        }
        JsonValue::Object(object) if !object.is_empty() => {
            out.push('{');
            for (index, (key, item)) in object.iter_in_property_order().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(indent, depth + 1, out);
                out.push_str(&JsonValue::String(key.to_string()).to_json_text());
                out.push_str(": ");
                write_indented(item, indent, depth + 1, out);
            }
            newline(indent, depth, out);
            out.push('}');
        }
        other => out.push_str(&other.to_json_text()),
    }
}

fn newline(indent: &str, depth: usize, out: &mut String) {
    out.push('\n');
    for _ in 0..depth {
        out.push_str(indent);
    }
}
