// MCP server configuration and the servers extensions register with `dpi.registerMcpServer()`.
//
// `core/mcp-servers.ts`. The `mcpServers` entry itself is dpi-mcp's: the stdio and HTTP fields,
// `oauth`, `enabled`, `description`, `timeout`, and which transport an entry resolves to
// (`dpi_mcp::validate_mcp_server_config`). This module consumes that and adds only what the coding
// agent adds on top of it:
//
//   * dpi's own `exposure` and `toolExposure` fields, and their one legacy alias;
//   * `auth: { provider }`, which sends a dpi provider's token instead of doing MCP OAuth;
//   * the Client ID Metadata Document callback check, which dpi-mcp cannot decide on its own because
//     the documents belong to the application;
//   * the tool-name helpers, which are about dpi's tool set rather than about MCP;
//   * the registry extensions register servers in.
//
// So the shared validation is not reimplemented: [`validate_mcp_server_config`] calls dpi-mcp's, and
// only the checks the original layers after it are below.

use std::sync::{Arc, Mutex};

use dpi_ai_core::{JsonObject, JsonValue};
use dpi_mcp::{
    McpServerConfigOptions, McpServerConfigResult,
    validate_mcp_server_config as validate_shared_fields,
};
use serde_json::Value as WireValue;
use url::Url;

/// The tool that lists every connected server's resources.
pub const LIST_MCP_RESOURCES_TOOL: &str = "list_mcp_resources";

/// The tool that lists every connected server's resource templates.
pub const LIST_MCP_RESOURCE_TEMPLATES_TOOL: &str = "list_mcp_resource_templates";

/// The tool that reads one resource from one server.
pub const READ_MCP_RESOURCE_TOOL: &str = "read_mcp_resource";

/// The resource tools, which reach every server rather than one.
const MCP_RESOURCE_TOOLS: [&str; 3] = [
    LIST_MCP_RESOURCES_TOOL,
    LIST_MCP_RESOURCE_TEMPLATES_TOOL,
    READ_MCP_RESOURCE_TOOL,
];

/// The characters a JavaScript regular expression's `.` does not match.
///
/// A pattern's `*` becomes `.*` in the original, and an un-flagged `RegExp`'s `.` stops at a line
/// terminator. Tool names never contain one, but the matcher reproduces the rule rather than assuming
/// it: a config could name `a*` and a tool called `a\nb` must then not match.
const LINE_TERMINATORS: [char; 4] = ['\n', '\r', '\u{2028}', '\u{2029}'];

/// Whether a tool comes from MCP: a server tool (`mcp__<server>__<tool>`) or a resource tool.
#[must_use]
pub fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with("mcp__") || MCP_RESOURCE_TOOLS.contains(&name)
}

/// A matcher for tool names, where each entry is an exact name or a pattern whose `*` matches any
/// run of characters.
///
/// The original builds one `RegExp` per pattern and keeps the rest in a set. This keeps the same
/// split, and matches patterns with [`pattern_matches`] rather than a regex engine: the pattern
/// language has exactly one metacharacter, so a matcher is a two-row scan over the characters.
pub fn create_tool_name_matcher(entries: &[String]) -> impl Fn(&str) -> bool + use<> {
    let names: Vec<String> = entries
        .iter()
        .filter(|entry| !entry.contains('*'))
        .cloned()
        .collect();
    let patterns: Vec<String> = entries
        .iter()
        .filter(|entry| entry.contains('*'))
        .cloned()
        .collect();
    move |name: &str| {
        names.iter().any(|entry| entry == name)
            || patterns
                .iter()
                .any(|pattern| pattern_matches(pattern, name))
    }
}

/// Whether a whole `pattern` matches `name`, with `*` matching any run of non-line-terminator
/// characters.
///
/// Every other character is literal, which is what the original's escaping of the pattern's
/// metacharacters amounts to.
#[must_use]
pub fn pattern_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    // `reachable[i]` is whether the pattern read so far matches the name's first `i` characters.
    let mut reachable = vec![false; name.len() + 1];
    reachable[0] = true;
    for &token in &pattern {
        let mut next = vec![false; name.len() + 1];
        if token == '*' {
            for index in 0..=name.len() {
                // A star matches nothing from where the previous row reached, or one more character
                // than it already matched. A line terminator is where `.*` would stop, so a run
                // cannot be extended across one.
                next[index] = reachable[index]
                    || (index > 0
                        && next[index - 1]
                        && !LINE_TERMINATORS.contains(&name[index - 1]));
            }
        } else {
            for index in 1..=name.len() {
                next[index] = reachable[index - 1] && name[index - 1] == token;
            }
        }
        reachable = next;
    }
    reachable[name.len()]
}

/// How a server's tools reach the model, which is dpi's field rather than a shared one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpExposure {
    /// Callable from codemode scripts only; neither declared to the model nor listed in the
    /// codemode description.
    Codemode,
    /// Declared to the model once the `tool_search` tool loads them.
    Deferred,
    /// Declared to the model like any other tool.
    Direct,
    /// Registered but unreachable.
    Hidden,
}

/// The exposures in the order the original's error message lists them.
const MCP_EXPOSURES: [McpExposure; 4] = [
    McpExposure::Codemode,
    McpExposure::Deferred,
    McpExposure::Direct,
    McpExposure::Hidden,
];

impl McpExposure {
    /// The exposure's spelling in a config file.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            McpExposure::Codemode => "codemode",
            McpExposure::Deferred => "deferred",
            McpExposure::Direct => "direct",
            McpExposure::Hidden => "hidden",
        }
    }

    /// The exposure a config value names, or `None` when it names none of them.
    ///
    /// An alias is not accepted here: [`resolve_exposure_alias`] has already replaced it by the time
    /// a config is checked.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        MCP_EXPOSURES
            .into_iter()
            .find(|exposure| exposure.as_str() == value)
    }
}

/// The exposure an older name stands for; a value that is not an alias is returned unchanged.
///
/// `codemode-deferred` predates `codemode` and is still accepted in configs, replaced by its current
/// name when an entry is validated.
#[must_use]
pub fn resolve_exposure_alias(value: &str) -> &str {
    match value {
        "codemode-deferred" => "codemode",
        other => other,
    }
}

/// A validated server entry: the `mcpServers` object, tagged with the transport it resolves to.
///
/// The entry is kept as JSON rather than as typed fields because dpi-mcp's shared fields are the
/// application's to pass through, and because a validated entry is written back to `mcp.json`: the
/// object preserves the file's key order, where dpi-mcp's `serde_json::Map` sorts the keys.
#[derive(Clone, Debug, PartialEq)]
pub enum McpServerConfig {
    /// A server dpi starts as a child process.
    Stdio(JsonObject),
    /// A server reached over streamable HTTP.
    Http(JsonObject),
}

impl McpServerConfig {
    /// The entry's fields.
    #[must_use]
    pub fn as_object(&self) -> &JsonObject {
        match self {
            McpServerConfig::Stdio(entry) | McpServerConfig::Http(entry) => entry,
        }
    }

    /// The entry, consumed, for a caller that stores it.
    #[must_use]
    pub fn into_object(self) -> JsonObject {
        match self {
            McpServerConfig::Stdio(entry) | McpServerConfig::Http(entry) => entry,
        }
    }

    /// The transport's name, `"stdio"` or `"http"`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            McpServerConfig::Stdio(_) => "stdio",
            McpServerConfig::Http(_) => "http",
        }
    }

    /// The `url` of an HTTP entry.
    #[must_use]
    pub fn url(&self) -> Option<&str> {
        self.as_object().get("url").and_then(JsonValue::as_str)
    }

    /// The dpi provider whose token the entry sends, when it sets `auth`.
    #[must_use]
    pub fn auth_provider(&self) -> Option<&str> {
        self.as_object()
            .get("auth")
            .and_then(JsonValue::as_object)
            .and_then(|auth| auth.get("provider"))
            .and_then(JsonValue::as_str)
    }

    /// The server's own exposure, which defaults to `codemode`.
    #[must_use]
    pub fn exposure(&self) -> McpExposure {
        self.as_object()
            .get("exposure")
            .and_then(JsonValue::as_str)
            .and_then(McpExposure::parse)
            .unwrap_or(McpExposure::Codemode)
    }

    /// The exposure of one tool: its `toolExposure` entry, else the server's own exposure.
    ///
    /// An exact name wins over patterns, and among patterns the first entry in the object wins, which
    /// is the original's rule and why the order is part of the config.
    #[must_use]
    pub fn tool_exposure(&self, tool_name: &str) -> McpExposure {
        let Some(overrides) = self
            .as_object()
            .get("toolExposure")
            .and_then(JsonValue::as_object)
        else {
            return self.exposure();
        };
        if let Some(exposure) = overrides
            .get(tool_name)
            .and_then(JsonValue::as_str)
            .and_then(McpExposure::parse)
        {
            return exposure;
        }
        for (pattern, entry) in overrides.iter() {
            let exposure = entry.as_str().and_then(McpExposure::parse);
            if pattern.contains('*') {
                if let Some(exposure) = exposure {
                    if pattern_matches(pattern, tool_name) {
                        return exposure;
                    }
                }
            }
        }
        self.exposure()
    }
}

/// Exposure of one tool of a server: its `toolExposure` entry, else the server's `exposure`.
///
/// The original's `getMcpToolExposure`, which is also [`McpServerConfig::tool_exposure`].
#[must_use]
pub fn get_mcp_tool_exposure(config: &McpServerConfig, tool_name: &str) -> McpExposure {
    config.tool_exposure(tool_name)
}

/// How a server entry is validated for the coding agent: dpi-mcp's shared fields, then dpi's own.
///
/// Returns a copy of the entry with exposure aliases resolved, or the original's error message.
pub fn validate_mcp_server_config(name: &str, raw: &JsonValue) -> Result<McpServerConfig, String> {
    let resolved = resolve_exposure_aliases(raw);
    let wire = WireValue::from(resolved.clone());
    let check_callback = |callback_url: Option<&str>| {
        if is_client_metadata_document_callback(callback_url) {
            None
        } else {
            Some(
                "oauth.clientRegistration \"cimd\" requires oauth.callbackUrl on localhost or \
                 127.0.0.1 with path /callback"
                    .to_string(),
            )
        }
    };
    let options = McpServerConfigOptions {
        check_metadata_document_callback: Some(&check_callback),
    };
    let http = match validate_shared_fields(name, &wire, &options) {
        McpServerConfigResult::Http(_) => true,
        McpServerConfigResult::Stdio(_) => false,
        McpServerConfigResult::Invalid { error } => return Err(error),
    };
    // The entry comes from `resolved` rather than from dpi-mcp's result: that result is a
    // `serde_json::Map`, which sorts keys, and a validated entry may be written back to a config file.
    let entry = resolved
        .as_object()
        .cloned()
        .expect("a validated entry is an object");
    if let Some(error) = check_exposures(&entry) {
        return Err(format!("server \"{name}\": {error}"));
    }
    if http {
        if let Some(error) = check_auth(&entry) {
            return Err(format!("server \"{name}\": {error}"));
        }
    }
    Ok(if http {
        McpServerConfig::Http(entry)
    } else {
        McpServerConfig::Stdio(entry)
    })
}

/// Whether dpi's Client ID Metadata Documents list a redirect URI for the loopback `callback_url`.
///
/// They list `/callback` on localhost and 127.0.0.1 on any port; `[::1]` is not among them, so a
/// callback there never matches. Without a `callbackUrl`, dpi uses such a URI itself.
#[must_use]
pub fn is_client_metadata_document_callback(callback_url: Option<&str>) -> bool {
    let Some(callback_url) = callback_url else {
        return true;
    };
    let Ok(url) = Url::parse(callback_url) else {
        return false;
    };
    hostname(&url) != "[::1]" && url.path() == "/callback"
}

/// The entry with exposure aliases replaced by their current names, other fields untouched.
fn resolve_exposure_aliases(raw: &JsonValue) -> JsonValue {
    let Some(entry) = raw.as_object() else {
        // Not an object: dpi-mcp reports that, and there is nothing here to rewrite.
        return raw.clone();
    };
    let mut resolved = entry.clone();
    // Assigning an existing key keeps its position, as `{ ...value, exposure }` does.
    if let Some(exposure) = entry.get("exposure").and_then(JsonValue::as_str) {
        resolved.insert("exposure", resolve_exposure_alias(exposure));
    }
    if let Some(overrides) = entry.get("toolExposure").and_then(JsonValue::as_object) {
        let mut mapped = JsonObject::new();
        for (tool, value) in overrides.iter() {
            match value.as_str() {
                Some(exposure) => mapped.insert(tool, resolve_exposure_alias(exposure)),
                None => mapped.insert(tool, value.clone()),
            }
        }
        resolved.insert("toolExposure", mapped);
    }
    JsonValue::Object(resolved)
}

/// Checks `exposure` and `toolExposure`, which dpi-mcp does not know about.
fn check_exposures(entry: &JsonObject) -> Option<String> {
    let exposures = MCP_EXPOSURES
        .iter()
        .map(|exposure| format!("\"{}\"", exposure.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(exposure) = entry.get("exposure") {
        if exposure.as_str().and_then(McpExposure::parse).is_none() {
            return Some(format!("exposure must be one of {exposures}"));
        }
    }
    if let Some(tool_exposure) = entry.get("toolExposure") {
        let Some(overrides) = tool_exposure.as_object() else {
            return Some("toolExposure must map tool names to exposures".to_string());
        };
        for (tool, value) in overrides.iter() {
            if value.as_str().and_then(McpExposure::parse).is_none() {
                return Some(format!(
                    "toolExposure \"{tool}\" must be one of {exposures}"
                ));
            }
        }
    }
    None
}

/// The hosts `auth` may send a credential to over plain HTTP.
const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// Checks `auth`, which sends a provider's credential to the server's URL.
///
/// The URL was already checked to be HTTP or HTTPS by dpi-mcp, which is why this only decides whether
/// sending a credential there is acceptable.
fn check_auth(entry: &JsonObject) -> Option<String> {
    let auth = entry.get("auth")?;
    let provider = auth
        .as_object()
        .and_then(|auth| auth.get("provider"))
        .and_then(JsonValue::as_str)
        .filter(|provider| !provider.is_empty());
    if provider.is_none() {
        return Some("auth.provider must be a provider name".to_string());
    }
    let url = entry.get("url").and_then(JsonValue::as_str)?;
    let parsed = Url::parse(url).ok()?;
    if parsed.scheme() != "https" && !LOOPBACK_HOSTS.contains(&hostname(&parsed).as_str()) {
        return Some(
            "auth requires an https URL, or http on localhost, 127.0.0.1, or [::1]".into(),
        );
    }
    None
}

/// `URL.hostname`: lowercase for a name, bracketed for IPv6, which is the spelling the loopback
/// list and the metadata-document check compare against.
fn hostname(url: &Url) -> String {
    match url.host() {
        Some(url::Host::Ipv6(address)) => format!("[{address}]"),
        Some(host) => host.to_string(),
        None => String::new(),
    }
}

/// A server an extension registered with `dpi.registerMcpServer()`.
#[derive(Clone, Debug, PartialEq)]
pub struct RegisteredMcpServer {
    /// The name the server's tools are namespaced under.
    pub name: String,
    /// The validated entry.
    pub config: McpServerConfig,
    /// The extension that registered it, which owns it.
    pub extension_path: String,
}

/// One registration an extension sent across the JavaScript bridge, in call order.
///
/// A function is not a value the host can hold, so `dpi.registerMcpServer(name, config)` hands its
/// config over as JSON text and the host stores it in [`crate::extensions::js::api::HostBridge`]'s
/// queue. Whoever owns a registry drains the queue with `take_*` semantics - mirroring the provider
/// queue - so a registration is applied once, in order, and a drain answers nothing the second time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpServerRequest {
    /// `dpi.registerMcpServer(name, config)`, with the config as the text the prelude serialised.
    Register {
        /// The name the server's tools are namespaced under.
        name: String,
        /// The entry, as JSON text.
        config: String,
        /// The extension that registered it, which owns it.
        owner: String,
    },
    /// `dpi.unregisterMcpServer(name)`.
    Unregister {
        /// The server to remove.
        name: String,
        /// The extension asking, which must be the owner.
        owner: String,
    },
}

/// Registers a server an extension asked for, `registerMcpServer`.
///
/// The three refusals are the original's: an invalid configuration, a name another extension already
/// owns, and a name that differs from a registered one only in `-` versus `_` and would therefore
/// share its tool namespace.
///
/// # Errors
///
/// `Invalid MCP server registered by extension "<path>": <reason>`,
/// `MCP server "<name>" is already registered by extension "<owner>"`, or
/// `MCP server "<name>" conflicts with registered server "<clash>"`.
pub fn register_extension_server(
    registry: &McpServerRegistry,
    name: &str,
    config: &JsonValue,
    extension_path: &str,
) -> Result<(), String> {
    let validated = match validate_mcp_server_config(name, config) {
        Ok(validated) => validated,
        Err(reason) => {
            return Err(format!(
                "Invalid MCP server registered by extension \"{extension_path}\": {reason}"
            ));
        }
    };
    if let Some(owner) = registry.get(name).map(|server| server.extension_path)
        && owner != extension_path
    {
        return Err(format!(
            "MCP server \"{name}\" is already registered by extension \"{owner}\""
        ));
    }
    // Names that differ only in `-` and `_` would share a namespace.
    if let Some(clash) = registry.list().into_iter().find(|server| {
        server.name != name && dpi_mcp::mcp_namespace(&server.name) == dpi_mcp::mcp_namespace(name)
    }) {
        return Err(format!(
            "MCP server \"{name}\" conflicts with registered server \"{}\"",
            clash.name
        ));
    }
    registry.register(RegisteredMcpServer {
        name: name.to_owned(),
        config: validated,
        extension_path: extension_path.to_owned(),
    });
    Ok(())
}

/// The registered servers as `dpi.getMcpServers()` answers them.
///
/// The original's `RegisteredMcpServer` is `{ name, config, extensionPath }`; the entry's fields are
/// passed through in their own order, so an extension comparing a config it registered reads back the
/// same text it wrote.
#[must_use]
pub fn registered_mcp_servers_json(servers: &[RegisteredMcpServer]) -> String {
    let entries = servers
        .iter()
        .map(|server| {
            let mut entry = JsonObject::new();
            entry.insert("name", JsonValue::String(server.name.clone()));
            entry.insert(
                "config",
                JsonValue::Object(server.config.as_object().clone()),
            );
            entry.insert(
                "extensionPath",
                JsonValue::String(server.extension_path.clone()),
            );
            JsonValue::Object(entry)
        })
        .collect();
    JsonValue::Array(entries).to_json_text()
}

/// The servers registered by the extensions of one runtime.
///
/// The original is a class over a `Map` with a change listener. The listener is called after every
/// change, so it is taken out of the lock before it runs: a listener that reads the registry (the one
/// the runner installs does) must not deadlock against the change that called it.
#[derive(Default)]
pub struct McpServerRegistry {
    state: Mutex<RegistryState>,
}

/// What the registry holds: servers in registration order, and the change listener.
#[derive(Default)]
struct RegistryState {
    servers: Vec<RegisteredMcpServer>,
    change_listener: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl McpServerRegistry {
    /// An empty registry with no change listener.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces a server, then tells the listener.
    ///
    /// Replacing keeps the server's position, as assigning to a `Map` key does. The caller checks
    /// ownership; the registry does not.
    pub fn register(&self, server: RegisteredMcpServer) {
        let listener = {
            let mut state = self.state.lock().expect("mcp server registry lock");
            match state
                .servers
                .iter_mut()
                .find(|existing| existing.name == server.name)
            {
                Some(existing) => *existing = server,
                None => state.servers.push(server),
            }
            state.change_listener.clone()
        };
        if let Some(listener) = listener {
            listener();
        }
    }

    /// Removes a server registered by `extension_path`.
    ///
    /// A server of another extension, or an unknown name, is left alone and the listener is not
    /// called.
    pub fn unregister(&self, name: &str, extension_path: &str) {
        let listener =
            {
                let mut state = self.state.lock().expect("mcp server registry lock");
                let Some(index) = state.servers.iter().position(|server| {
                    server.name == name && server.extension_path == extension_path
                }) else {
                    return;
                };
                state.servers.remove(index);
                state.change_listener.clone()
            };
        if let Some(listener) = listener {
            listener();
        }
    }

    /// One registered server.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<RegisteredMcpServer> {
        self.state
            .lock()
            .expect("mcp server registry lock")
            .servers
            .iter()
            .find(|server| server.name == name)
            .cloned()
    }

    /// Copies of the registered servers, in registration order.
    #[must_use]
    pub fn list(&self) -> Vec<RegisteredMcpServer> {
        self.state
            .lock()
            .expect("mcp server registry lock")
            .servers
            .clone()
    }

    /// Sets the listener called after every change, which the runner uses to emit
    /// `mcp_servers_change`.
    pub fn set_change_listener(&self, listener: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.state
            .lock()
            .expect("mcp server registry lock")
            .change_listener = listener;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> JsonValue {
        JsonValue::parse(text).expect("valid JSON")
    }

    #[test]
    fn mcp_tool_names_are_server_tools_and_resource_tools() {
        assert!(is_mcp_tool_name("mcp__docs__search"));
        assert!(is_mcp_tool_name(LIST_MCP_RESOURCES_TOOL));
        assert!(is_mcp_tool_name(READ_MCP_RESOURCE_TOOL));
        assert!(!is_mcp_tool_name("read"));
        assert!(!is_mcp_tool_name("mcp_docs"));
    }

    #[test]
    fn a_matcher_takes_exact_names_and_patterns() {
        let matcher = create_tool_name_matcher(&[
            "read".to_string(),
            "mcp__*".to_string(),
            "a.b".to_string(),
        ]);
        assert!(matcher("read"));
        assert!(matcher("mcp__docs__search"));
        assert!(matcher("a.b"));
        // `a.b` is a literal name, not a pattern: its dot matches only a dot.
        assert!(!matcher("axb"));
        assert!(!matcher("write"));
    }

    #[test]
    fn a_star_matches_any_run_but_not_a_line_terminator() {
        assert!(pattern_matches("*", ""));
        assert!(pattern_matches("a*b", "ab"));
        assert!(pattern_matches("a*b", "axxxb"));
        assert!(!pattern_matches("a*b", "axxx"));
        // `.` stops at a line terminator, so the star cannot consume one.
        assert!(!pattern_matches("a*b", "a\nb"));
        assert!(!pattern_matches("a*b", "a\nb\nc"));
        // `$` in a JavaScript pattern without the `m` flag is the end of the input, not "before a
        // final newline" as in some other dialects, so a trailing terminator is a mismatch.
        assert!(!pattern_matches("a*", "a\n"));
        assert!(pattern_matches("a*", "a"));
        assert!(pattern_matches("*a*", "xay"));
    }

    #[test]
    fn exposures_parse_and_keep_their_alias() {
        assert_eq!(McpExposure::parse("codemode"), Some(McpExposure::Codemode));
        assert_eq!(McpExposure::parse("direct"), Some(McpExposure::Direct));
        assert_eq!(McpExposure::parse("codemode-deferred"), None);
        assert_eq!(resolve_exposure_alias("codemode-deferred"), "codemode");
        assert_eq!(resolve_exposure_alias("hidden"), "hidden");
    }

    #[test]
    fn a_valid_entry_keeps_its_fields_and_transport() {
        let config = validate_mcp_server_config(
            "files",
            &entry(r#"{"command":"npx","args":["-y","server"],"env":{"A":"1"}}"#),
        )
        .expect("valid");
        assert_eq!(config.kind(), "stdio");
        assert_eq!(
            config.as_object().get("args"),
            Some(&entry(r#"["-y","server"]"#))
        );

        let config = validate_mcp_server_config(
            "docs",
            &entry(r#"{"url":"https://example.com/mcp","headers":{"Authorization":"Bearer x"}}"#),
        )
        .expect("valid");
        assert_eq!(config.kind(), "http");
        assert_eq!(config.url(), Some("https://example.com/mcp"));
        assert_eq!(config.exposure(), McpExposure::Codemode);
    }

    #[test]
    fn exposure_aliases_are_resolved_by_validation() {
        let config = validate_mcp_server_config(
            "s",
            &entry(r#"{"command":"x","exposure":"codemode-deferred"}"#),
        )
        .expect("valid");
        assert_eq!(
            config
                .as_object()
                .get("exposure")
                .and_then(JsonValue::as_str),
            Some("codemode")
        );
    }

    #[test]
    fn exposure_errors_carry_the_server_name() {
        assert_eq!(
            validate_mcp_server_config("s", &entry(r#"{"command":"x","exposure":"nope"}"#))
                .unwrap_err(),
            "server \"s\": exposure must be one of \"codemode\", \"deferred\", \"direct\", \"hidden\""
        );
        assert_eq!(
            validate_mcp_server_config("s", &entry(r#"{"command":"x","toolExposure":[]}"#))
                .unwrap_err(),
            "server \"s\": toolExposure must map tool names to exposures"
        );
        assert_eq!(
            validate_mcp_server_config(
                "s",
                &entry(r#"{"command":"x","toolExposure":{"read":"sometimes"}}"#)
            )
            .unwrap_err(),
            "server \"s\": toolExposure \"read\" must be one of \"codemode\", \"deferred\", \"direct\", \"hidden\""
        );
    }

    #[test]
    fn auth_needs_a_provider_and_a_safe_url() {
        assert_eq!(
            validate_mcp_server_config(
                "s",
                &entry(r#"{"url":"https://a.example","auth":{"provider":""}}"#)
            )
            .unwrap_err(),
            "server \"s\": auth.provider must be a provider name"
        );
        assert_eq!(
            validate_mcp_server_config(
                "s",
                &entry(r#"{"url":"https://a.example","auth":{"provider":"radius"}}"#)
            )
            .expect("valid")
            .auth_provider(),
            Some("radius")
        );
        assert_eq!(
            validate_mcp_server_config(
                "s",
                &entry(r#"{"url":"http://a.example/mcp","auth":{"provider":"radius"}}"#)
            )
            .unwrap_err(),
            "server \"s\": auth requires an https URL, or http on localhost, 127.0.0.1, or [::1]"
        );
        assert!(
            validate_mcp_server_config(
                "s",
                &entry(r#"{"url":"http://localhost:8080/mcp","auth":{"provider":"radius"}}"#)
            )
            .is_ok()
        );
    }

    #[test]
    fn tool_exposure_prefers_an_exact_name_then_the_first_pattern() {
        let config = validate_mcp_server_config(
            "s",
            &entry(
                r#"{"command":"x","exposure":"direct","toolExposure":{"read":"hidden","mcp__*":"deferred","*":"codemode"}}"#,
            ),
        )
        .expect("valid");
        assert_eq!(config.tool_exposure("read"), McpExposure::Hidden);
        assert_eq!(
            config.tool_exposure("mcp__docs__search"),
            McpExposure::Deferred
        );
        assert_eq!(config.tool_exposure("write"), McpExposure::Codemode);
    }

    #[test]
    fn the_metadata_document_callback_is_callback_on_loopback() {
        assert!(is_client_metadata_document_callback(None));
        assert!(is_client_metadata_document_callback(Some(
            "http://localhost:8080/callback"
        )));
        assert!(is_client_metadata_document_callback(Some(
            "http://127.0.0.1/callback"
        )));
        assert!(!is_client_metadata_document_callback(Some(
            "http://[::1]/callback"
        )));
        assert!(!is_client_metadata_document_callback(Some(
            "http://localhost/other"
        )));
        assert!(!is_client_metadata_document_callback(Some("not a url")));
    }

    #[test]
    fn the_registry_keeps_registration_order_and_ownership() {
        let registry = McpServerRegistry::new();
        let server = |name: &str, path: &str| RegisteredMcpServer {
            name: name.to_string(),
            config: validate_mcp_server_config("files", &entry(r#"{"command":"x"}"#))
                .expect("valid"),
            extension_path: path.to_string(),
        };
        registry.register(server("files", "/a"));
        registry.register(server("docs", "/b"));
        registry.register(server("files", "/a"));
        assert_eq!(
            registry
                .list()
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            vec!["files", "docs"]
        );
        // Another extension cannot unregister this one's server.
        registry.unregister("files", "/b");
        assert!(registry.get("files").is_some());
        registry.unregister("files", "/a");
        assert!(registry.get("files").is_none());
    }

    #[test]
    fn the_change_listener_runs_after_each_change() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = McpServerRegistry::new();
        let counter = Arc::clone(&calls);
        registry.set_change_listener(Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })));
        let config = validate_mcp_server_config("s", &entry(r#"{"command":"x"}"#)).expect("valid");
        registry.register(RegisteredMcpServer {
            name: "s".into(),
            config,
            extension_path: "/e".into(),
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        registry.unregister("s", "/other");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        registry.unregister("s", "/e");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        registry.set_change_listener(None);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
