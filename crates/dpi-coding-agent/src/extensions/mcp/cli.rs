// `dpi mcp`: add, remove, and check MCP servers and sign in to them outside a session.
//
// `extensions/mcp/cli.ts`. Agents run it through bash to configure servers, verify an `mcp.json`
// they wrote, and start an OAuth sign-in; the user only approves access in the browser. Running
// sessions pick up new credentials on their next turn.
//
// ## What is here
//
// The help page, the option parser (`--name value`, repeatable options, `--` and a positional limit
// as the command's own options' terminator), `add`, `remove`, `list` (text and `--json`), `login`
// and `logout`. Everything a command changes goes through `config.rs`, `oauth.rs` and `runtime.rs`,
// which are already ported; this file is the command surface. The command set is the original's
// five: `add`, `remove`, `list`, `login`, `logout` (plus `help`/`--help`); there is no `test` or
// `logs` subcommand in the original.
//
// ## Deviations
//
//   * **The browser sign-in uses dpi-ai's loopback callback server.** dpi-mcp's own
//     `loopback`/`callback` modules are not ported, so `login` binds
//     [`dpi_ai::oauth::callback_server::start_oauth_callback_server`], which renders the same success
//     sentence with the provider name `the MCP server` ("Signed in to the MCP server. You may now
//     close this page."). Its error pages and its reported failure text ("the MCP server sign-in
//     failed." / "the MCP server authorization failed: ...") are dpi-ai's wording, not MCP's
//     ("Authorization failed. You may close this window." / "Sign-in to MCP server ... failed: ...").
//   * **The callback server is bound before the flow's `state` exists**, so it accepts a callback
//     for any `state`. The exchange still pins the PKCE verifier, redirect URI and stored `state`
//     through [`dpi_mcp::oauth::provider::McpOAuthProvider`], so a code from another sign-in fails at
//     the token endpoint; the browser path cannot compare `state` before that. A pasted redirect
//     URL is checked against the state in [`pasted_response`].
//   * **The callback's `iss` is not forwarded.** dpi-ai's callback server passes only the `code`, so
//     RFC 9207 issuer validation is skipped on the browser path. A pasted redirect URL is parsed
//     here, and its `iss` is forwarded.
//   * **A pasted redirect URL is only offered on a terminal.** The original asks
//     `questionTerminal(...)` on stderr whenever stdin is a TTY and no `openUrl` was injected;
//     [`McpCommandOptions::prompt_for_redirect_url`] is that hook, and the default reads one line
//     from stdin on a blocking thread, so a pending prompt is not abortable and Ctrl+D ends it.
//   * **Provider tokens are read from `auth.json`, not refreshed.** The original builds a
//     `ModelRuntime` on the first `auth.provider` server and lets it refresh an expired OAuth
//     credential. This crate has no generated provider table to build that runtime from, so
//     [`create_provider_token_reader`] reads the stored credential, resolves a `!command`/`${VAR}`
//     key, and returns an OAuth access token only while it is unexpired. An expired token makes the
//     server answer 401, which is what the original's failure path reports too.
//   * **List reports are gathered one server at a time.** The original starts every connection at
//     once; the output and the exit code are the same, only the wall-clock time differs.
//   * **`index.rs`'s `render_servers_section` is not used here.** It is the system-prompt section,
//     not the `list` format; `list` prints its own lines and JSON object, as the original does.
//   * **Config edit failures carry the path twice for an I/O error.** `McpConfigEditError`'s
//     `Display` prefixes the path (the original's parse/shape errors already do), so an I/O failure
//     reads `Could not update <path>: <path>: <os error>` where the original prints the OS message
//     alone. The parse and shape messages are identical.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dpi_ai::http::ReqwestClient;
use dpi_ai::oauth::callback_server::{OAuthCallbackServerOptions, start_oauth_callback_server};
use dpi_ai_core::json_pretty::to_json_pretty_text;
use dpi_ai_core::{JsonObject, JsonValue};
use dpi_mcp::error::McpError;
use dpi_mcp::fetch_reqwest::ReqwestFetch;
use dpi_mcp::oauth::flow::{OAuthFlowOptions, OAuthFlowResult, authorize_mcp};
use dpi_mcp::oauth::provider::{
    McpOAuthProvider, McpOAuthProviderOptions, McpOAuthStateStore, RedirectHandler,
};
use dpi_mcp::oauth::types::OAuthClientMetadata;

use crate::config::{DEFAULT_APP_NAME, DEFAULT_CONFIG_DIR_NAME};
use crate::core::auth_storage::read_stored_credential;
use crate::extensions::mcp::config::{
    LoadedMcpConfig, McpConfigLoadOptions, McpConfigScope, McpServerEntry, add_mcp_server_config,
    get_mcp_tool_exposure, load_mcp_config, remove_mcp_server_config,
};
use crate::extensions::mcp::log::McpServerLog;
use crate::extensions::mcp::oauth::{
    McpOAuthCredentialStore, McpOAuthServerStore, McpOAuthSettings,
};
use crate::extensions::mcp::runtime::{
    McpServerConnection, McpServerConnectionCallbacks, McpServerConnectionOptions,
    McpTransportFactory, ProviderTokenReader, ServerState, create_default_transport,
};
use crate::mcp_servers::validate_mcp_server_config;
use crate::trust_manager::{CONFIG_DIR_NAME, ProjectTrustDecision, ProjectTrustStore};
use crate::utils::open_browser::open_browser;

/// The sign-in time limit when `--timeout` is absent.
pub const DEFAULT_LOGIN_TIMEOUT_SECONDS: f64 = 300.0;

/// A prompt for the redirect URL a browser could not deliver to loopback.
///
/// `questionTerminal`'s hook in the original's `waitForRedirectUrl`: resolves to the pasted line, or
/// `None` when the user cancelled.
pub type RedirectUrlPrompt =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

/// What [`run_mcp_command`] prints and the services it reads.
///
/// The original takes the same shape as `McpCommandOptions`, with every hook defaulted: the log
/// lines to console output, the credential store to `<agent_dir>/mcp-auth.json`, the browser to the
/// platform handler. A test supplies its own log and error sinks and therefore needs no terminal.
// The callbacks are the command's seams (browser, redirect prompt, log sinks); a named type per
// closure would add names without adding meaning.
#[allow(clippy::type_complexity)]
pub struct McpCommandOptions {
    /// The project directory, whose `.dpi/mcp.json` is read when the project is trusted.
    pub cwd: PathBuf,
    /// The agent directory, holding `mcp.json`, `mcp-auth.json`, `trust.json` and `mcp.log`.
    pub agent_dir: PathBuf,
    /// The OAuth credential store. Defaults to `<agent_dir>/mcp-auth.json`.
    pub credentials: Option<Arc<McpOAuthCredentialStore>>,
    /// The current token of a dpi provider, for servers with `auth.provider`. Defaults to a reader of
    /// the agent directory's `auth.json`.
    pub provider_token: Option<ProviderTokenReader>,
    /// How to open the authorization URL. Defaults to the platform browser.
    pub open_url: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// How to ask for a redirect URL. Defaults to a stdin prompt when stdin is a terminal and no
    /// `open_url` was supplied, which is the original's `interactive` rule.
    pub prompt_for_redirect_url: Option<RedirectUrlPrompt>,
    /// The line sink. Defaults to `println!`.
    pub log: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// The error-line sink. Defaults to `eprintln!`.
    pub error: Option<Arc<dyn Fn(&str) + Send + Sync>>,
}

impl McpCommandOptions {
    /// Options for one project and agent directory, with the original's defaults.
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
            credentials: None,
            provider_token: None,
            open_url: None,
            prompt_for_redirect_url: None,
            log: None,
            error: None,
        }
    }
}

impl Clone for McpCommandOptions {
    fn clone(&self) -> Self {
        Self {
            cwd: self.cwd.clone(),
            agent_dir: self.agent_dir.clone(),
            credentials: self.credentials.clone(),
            provider_token: self.provider_token.clone(),
            open_url: self.open_url.clone(),
            prompt_for_redirect_url: self.prompt_for_redirect_url.clone(),
            log: self.log.clone(),
            error: self.error.clone(),
        }
    }
}

/// How an option consumes its value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OptionKind {
    /// Takes no value.
    Flag,
    /// Takes one value; a repeat keeps the last.
    Value,
    /// Takes one value; repeats are collected in order.
    List,
}

/// `-l`/`--local` match `dpi install`.
fn option_alias(option: &str) -> &str {
    match option {
        "-l" => "--local",
        other => other,
    }
}

/// Parsed options: positional arguments, scalar and flag values, and repeated values.
struct ParsedOptions {
    positional: Vec<String>,
    /// A flag is `None`, a value option is its last value.
    values: HashMap<String, Option<String>>,
    lists: HashMap<String, Vec<String>>,
}

impl ParsedOptions {
    fn has(&self, option: &str) -> bool {
        self.values.contains_key(option)
    }

    fn value(&self, option: &str) -> Option<&str> {
        self.values.get(option).and_then(Option::as_deref)
    }
}

/// Parses `--name value` options.
///
/// Returns `None` after reporting an unknown option or a missing value. `--` ends the options, as
/// does reaching `max_positionals` positional arguments: the remaining arguments are positional, so
/// a command's own options (`add <server> <command> --flag`) are passed through.
fn parse_options(
    args: &[String],
    known: &[(&str, OptionKind)],
    error: &dyn Fn(&str),
    max_positionals: usize,
) -> Option<ParsedOptions> {
    let mut positional = Vec::new();
    let mut values = HashMap::new();
    let mut lists: HashMap<String, Vec<String>> = HashMap::new();
    let mut index = 0;
    while index < args.len() {
        let typed = args[index].as_str();
        let arg = option_alias(typed);
        if arg == "--" || positional.len() >= max_positionals {
            let start = if arg == "--" { index + 1 } else { index };
            positional.extend(args[start..].iter().cloned());
            break;
        }
        if !arg.starts_with("--") {
            positional.push(arg.to_string());
            index += 1;
            continue;
        }
        let name = &arg[2..];
        let Some((_, kind)) = known.iter().find(|(known, _)| *known == name) else {
            error(&format!(
                "Unknown option {typed}.\n{}",
                help_hint(DEFAULT_APP_NAME)
            ));
            return None;
        };
        match kind {
            OptionKind::Flag => {
                values.insert(name.to_string(), None);
                index += 1;
            }
            OptionKind::Value | OptionKind::List => {
                index += 1;
                let Some(value) = args.get(index) else {
                    error(&format!("{arg} needs a value."));
                    return None;
                };
                if *kind == OptionKind::List {
                    lists
                        .entry(name.to_string())
                        .or_default()
                        .push(value.clone());
                } else {
                    values.insert(name.to_string(), Some(value.clone()));
                }
                index += 1;
            }
        }
    }
    Some(ParsedOptions {
        positional,
        values,
        lists,
    })
}

/// Levenshtein distance, to suggest a configured server name for a mistyped one.
fn edit_distance(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b_chars.len()).collect();
    for (i, a_char) in a.chars().enumerate() {
        let mut current = vec![i + 1];
        for (j, b_char) in b_chars.iter().enumerate() {
            current.push(
                (previous[j + 1] + 1)
                    .min(current[j] + 1)
                    .min(previous[j] + usize::from(a_char != *b_char)),
            );
        }
        previous = current;
    }
    previous[b_chars.len()]
}

/// Parses `KEY=VALUE` pairs of a repeatable option into an object.
fn parse_pairs(
    option: &str,
    pairs: Option<&Vec<String>>,
    error: &dyn Fn(&str),
) -> Option<JsonObject> {
    let Some(pairs) = pairs else {
        return Some(JsonObject::new());
    };
    let mut record = JsonObject::new();
    for pair in pairs {
        let Some(separator) = pair.find('=').filter(|separator| *separator > 0) else {
            error(&format!("--{option} expects KEY=VALUE, got \"{pair}\"."));
            return None;
        };
        record.insert(&pair[..separator], &pair[separator + 1..]);
    }
    Some(record)
}

/// The help page, with the app and config-directory names the original interpolates.
fn help_text(app_name: &str, config_dir_name: &str) -> String {
    format!(
        "Usage:
  {app_name} mcp add <server> [options] -- <command> [args...]
  {app_name} mcp add <server> [options] --url <url>
  {app_name} mcp remove <server> [-l]
  {app_name} mcp list [--json]
  {app_name} mcp login <server> [-l] [--timeout <seconds>]
  {app_name} mcp logout <server> [-l]

Configure and check MCP servers and sign in to OAuth servers without starting a session.
Reads ~/{config_dir_name}/agent/mcp.json and, in trusted projects, {config_dir_name}/mcp.json.

Commands:
  add <server>            Add or replace a server in mcp.json
  remove <server>         Remove a server from mcp.json
  list                    Show state, tools, and errors (exits 1 on failure)
  login <server>          Sign in through the browser
  logout <server>         Delete the stored OAuth credentials

Options for add, remove, login, and logout:
  -l, --local             Use {config_dir_name}/mcp.json in the current project instead of the global file

Options for add:
  --url <url>             Streamable HTTP server URL (instead of a command)
  --env <KEY=VALUE>       Environment variable for a stdio server (repeatable)
  --cwd <dir>             Working directory for a stdio server
  --header <KEY=VALUE>    HTTP header (repeatable)
  --bearer-token-env-var <NAME>
                          Send \"Authorization: Bearer ${{NAME}}\"
  --oauth-client-id <id>  Pre-registered OAuth client id
  --oauth-client-secret <secret>
                          OAuth client secret (may be ${{NAME}} or !command)
  --oauth-callback-port <port>
                          Fixed OAuth callback port
  --oauth-client-name <name>
                          Client name sent when registering with the OAuth server
  --oauth-client-registration <mode>
                          auto (default), cimd, or dcr
  --exposure <mode>       codemode (default), deferred, direct, or hidden
  --description <text>    What the server offers, shown in the system prompt

Other options:
  --json                  Print the list as JSON
  --timeout <seconds>     Time limit for the whole sign-in (default: 300)"
    )
}

/// `Use "dpi mcp --help" for usage.`, the dim line after most errors.
fn help_hint(app_name: &str) -> String {
    format!("Use \"{app_name} mcp --help\" for usage.")
}

/// The project `mcp.json` a `--local` command edits.
fn project_config_path(cwd: &Path) -> PathBuf {
    cwd.join(CONFIG_DIR_NAME).join("mcp.json")
}

/// Whether the project is trusted. A store that cannot be read is treated as untrusted, which only
/// hides the project file and is what the original's `!== true` test does with a missing answer.
fn project_is_trusted(agent_dir: &Path, cwd: &Path) -> bool {
    ProjectTrustStore::new(agent_dir)
        .get(cwd)
        .is_ok_and(|decision| decision == ProjectTrustDecision::Trusted)
}

/// Runs `dpi mcp <args>` and returns the exit code.
///
/// `args` are the words after `mcp`: the subcommand and its options.
pub async fn run_mcp_command(args: &[String], options: &McpCommandOptions) -> i32 {
    let log_sink = options
        .log
        .clone()
        .unwrap_or_else(|| Arc::new(|line: &str| println!("{line}")));
    let error_sink = options
        .error
        .clone()
        .unwrap_or_else(|| Arc::new(|line: &str| eprintln!("{line}")));
    let log = |line: String| log_sink(&line);
    let report = |line: String| error_sink(&line);

    let Some((command, rest)) = args.split_first() else {
        log(help_text(DEFAULT_APP_NAME, DEFAULT_CONFIG_DIR_NAME));
        return 0;
    };
    let command = command.as_str();
    if command == "help" || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        log(help_text(DEFAULT_APP_NAME, DEFAULT_CONFIG_DIR_NAME));
        return 0;
    }

    let project_config = project_config_path(&options.cwd);
    if command == "add" || command == "remove" {
        return if command == "add" {
            add(rest, &project_config, options, &log, &report)
        } else {
            remove(rest, &project_config, options, &log, &report)
        };
    }

    let project_trusted = project_is_trusted(&options.agent_dir, &options.cwd);
    let loaded = load_mcp_config(&McpConfigLoadOptions {
        agent_dir: options.agent_dir.clone(),
        cwd: options.cwd.clone(),
        project_trusted,
    });
    let untrusted_note = (!project_trusted && project_config.exists()).then(|| {
        format!(
            "{} is ignored because the project is not trusted. Start {DEFAULT_APP_NAME} in the project to trust it.",
            project_config.display()
        )
    });
    let credentials = options
        .credentials
        .clone()
        .unwrap_or_else(|| Arc::new(McpOAuthCredentialStore::new(&options.agent_dir)));
    let provider_token = options
        .provider_token
        .clone()
        .unwrap_or_else(|| create_provider_token_reader(&options.agent_dir));

    match command {
        "list" => {
            let Some(parsed) = parse_options(
                rest,
                &[("json", OptionKind::Flag)],
                &|line| error_sink(line),
                usize::MAX,
            ) else {
                return 1;
            };
            if !parsed.positional.is_empty() {
                report(format!(
                    "Usage: {DEFAULT_APP_NAME} mcp list [--json]\n{}",
                    help_hint(DEFAULT_APP_NAME)
                ));
                return 1;
            }
            list(
                &loaded,
                parsed.has("json"),
                untrusted_note.as_deref(),
                options,
                credentials,
                provider_token,
                &log,
                &report,
            )
            .await
        }
        "login" | "logout" => {
            let known: &[(&str, OptionKind)] = if command == "login" {
                &[("local", OptionKind::Flag), ("timeout", OptionKind::Value)]
            } else {
                &[("local", OptionKind::Flag)]
            };
            let Some(parsed) = parse_options(rest, known, &|line| error_sink(line), usize::MAX)
            else {
                return 1;
            };
            if parsed.positional.is_empty() || parsed.positional.len() > 1 {
                report(format!(
                    "Usage: {DEFAULT_APP_NAME} mcp {command} <server> [-l]\n{}",
                    help_hint(DEFAULT_APP_NAME)
                ));
                return 1;
            }
            let name = parsed.positional[0].as_str();
            let Some(entry) = loaded.servers.iter().find(|server| server.name == name) else {
                let names: Vec<&str> = loaded
                    .servers
                    .iter()
                    .map(|server| server.name.as_str())
                    .collect();
                let suggestion = names
                    .iter()
                    .copied()
                    .find(|candidate| edit_distance(candidate, name) <= 2);
                let configured = if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                };
                report(format!(
                    "No MCP server named \"{name}\".{}{} Configured: {configured}.",
                    suggestion.map_or_else(String::new, |candidate| format!(
                        " Did you mean \"{candidate}\"?"
                    )),
                    untrusted_note
                        .as_ref()
                        .map_or_else(String::new, |note| format!(" {note}"))
                ));
                return 1;
            };
            if parsed.has("local") && entry.scope != Some(McpConfigScope::Project) {
                report(format!(
                    "MCP server \"{name}\" is defined in {}, not in the project; omit --local.",
                    entry.source
                ));
                return 1;
            }
            if let Some(auth_provider) = entry.config.auth_provider() {
                report(format!(
                    "MCP server \"{name}\" uses the credentials of provider \"{auth_provider}\". Run \"{DEFAULT_APP_NAME} auth {command} {auth_provider}\"."
                ));
                return 1;
            }
            let connection = create_connection(entry, options, credentials.clone(), provider_token);
            let Some(url) = connection.oauth_url() else {
                report(format!(
                    "MCP server \"{name}\" does not use OAuth. Only HTTP servers without an Authorization header do."
                ));
                return 1;
            };
            if command == "logout" {
                let removed = credentials.remove(name, &url);
                log(if removed {
                    format!("Signed out of MCP server \"{name}\".")
                } else {
                    format!("No stored credentials for MCP server \"{name}\".")
                });
                return 0;
            }
            let timeout = parsed
                .value("timeout")
                .map_or(DEFAULT_LOGIN_TIMEOUT_SECONDS, |value| {
                    js_number(value).unwrap_or(f64::NAN)
                });
            if !timeout.is_finite() || timeout <= 0.0 {
                report("--timeout must be a positive number of seconds.".to_string());
                return 1;
            }
            let outcome = login(
                entry,
                &connection,
                &url,
                timeout * 1000.0,
                options,
                credentials,
                &log,
                &report,
            )
            .await;
            connection.close().await;
            outcome
        }
        other => {
            report(format!(
                "Unknown mcp command \"{other}\".\n{}",
                help_hint(DEFAULT_APP_NAME)
            ));
            1
        }
    }
}

/// `Number(value)` for a decimal string: an empty string is zero and anything unparsable is `NaN`.
fn js_number(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok()
}

/// A JSON number for `Number(value)`, or `null` when it is `NaN` or infinite, as `JSON.stringify`
/// writes those.
fn json_number(value: Option<f64>) -> JsonValue {
    match value.filter(|number| number.is_finite()) {
        Some(number) => JsonValue::from(number),
        None => JsonValue::Null,
    }
}

/// `add <server> [options] (--url <url> | -- <command> [args...])`.
fn add(
    args: &[String],
    project_config: &Path,
    options: &McpCommandOptions,
    log: &dyn Fn(String),
    error: &dyn Fn(String),
) -> i32 {
    let usage = format!(
        "Usage: {DEFAULT_APP_NAME} mcp add <server> [options] (--url <url> | -- <command> [args...])\n{}",
        help_hint(DEFAULT_APP_NAME)
    );
    let known = [
        ("local", OptionKind::Flag),
        ("url", OptionKind::Value),
        ("env", OptionKind::List),
        ("cwd", OptionKind::Value),
        ("header", OptionKind::List),
        ("bearer-token-env-var", OptionKind::Value),
        ("oauth-client-id", OptionKind::Value),
        ("oauth-client-secret", OptionKind::Value),
        ("oauth-callback-port", OptionKind::Value),
        ("oauth-client-name", OptionKind::Value),
        ("oauth-client-registration", OptionKind::Value),
        ("exposure", OptionKind::Value),
        ("description", OptionKind::Value),
    ];
    let Some(parsed) = parse_options(args, &known, &|line| error(line.to_string()), 2) else {
        return 1;
    };
    let Some(name) = parsed.positional.first() else {
        error(usage);
        return 1;
    };
    let name = name.as_str();
    let command = &parsed.positional[1..];
    let url = parsed.value("url");
    if url.is_none() == command.is_empty() {
        error(usage);
        return 1;
    }

    const HTTP_ONLY: [&str; 7] = [
        "header",
        "bearer-token-env-var",
        "oauth-client-id",
        "oauth-client-secret",
        "oauth-callback-port",
        "oauth-client-name",
        "oauth-client-registration",
    ];
    const STDIO_ONLY: [&str; 2] = ["env", "cwd"];
    let misplaced = if url.is_none() {
        &HTTP_ONLY[..]
    } else {
        &STDIO_ONLY[..]
    }
    .iter()
    .find(|option| {
        let name: &str = option;
        parsed.has(name) || parsed.lists.contains_key(name)
    });
    if let Some(misplaced) = misplaced {
        error(format!(
            "--{misplaced} only applies to {}.",
            if url.is_none() {
                "HTTP servers (--url)"
            } else {
                "stdio servers"
            }
        ));
        return 1;
    }

    let mut config = JsonObject::new();
    if let Some(url) = url {
        let Some(mut headers) = parse_pairs("header", parsed.lists.get("header"), &|line| {
            error(line.to_string());
        }) else {
            return 1;
        };
        if let Some(bearer) = parsed.value("bearer-token-env-var") {
            headers.insert("Authorization", format!("Bearer ${{{bearer}}}"));
        }
        config.insert("url", url);
        if !headers.is_empty() {
            config.insert("headers", headers);
        }
        let mut oauth = JsonObject::new();
        if let Some(client_id) = parsed.value("oauth-client-id") {
            oauth.insert("clientId", client_id);
        }
        if let Some(client_secret) = parsed.value("oauth-client-secret") {
            oauth.insert("clientSecret", client_secret);
        }
        if let Some(port) = parsed.value("oauth-callback-port") {
            oauth.insert("callbackPort", json_number(js_number(port)));
        }
        if let Some(client_name) = parsed.value("oauth-client-name") {
            oauth.insert("clientName", client_name);
        }
        if let Some(registration) = parsed.value("oauth-client-registration") {
            oauth.insert("clientRegistration", registration);
        }
        if !oauth.is_empty() {
            config.insert("oauth", oauth);
        }
    } else {
        let Some(env) = parse_pairs("env", parsed.lists.get("env"), &|line| {
            error(line.to_string());
        }) else {
            return 1;
        };
        config.insert("command", command[0].as_str());
        if command.len() > 1 {
            config.insert(
                "args",
                JsonValue::Array(
                    command[1..]
                        .iter()
                        .map(|arg| JsonValue::from(arg.as_str()))
                        .collect(),
                ),
            );
        }
        if !env.is_empty() {
            config.insert("env", env);
        }
        if let Some(cwd) = parsed.value("cwd") {
            config.insert("cwd", cwd);
        }
    }
    if let Some(exposure) = parsed.value("exposure") {
        config.insert("exposure", exposure);
    }
    if let Some(description) = parsed.value("description") {
        config.insert("description", description);
    }
    let validated = match validate_mcp_server_config(name, &JsonValue::Object(config)) {
        Ok(validated) => validated,
        Err(validation_error) => {
            error(validation_error);
            return 1;
        }
    };

    let project = parsed.has("local");
    let path = if project {
        project_config.to_path_buf()
    } else {
        options.agent_dir.join("mcp.json")
    };
    let scope = if project { "project" } else { "global" };
    let replaced = match add_mcp_server_config(&path, name, &validated) {
        Ok(replaced) => replaced,
        Err(add_error) => {
            error(format!("Could not update {}: {add_error}", path.display()));
            return 1;
        }
    };
    log(format!(
        "{} {scope} MCP server \"{name}\" in {}.",
        if replaced { "Replaced" } else { "Added" },
        path.display()
    ));
    if project && !project_is_trusted(&options.agent_dir, &options.cwd) {
        log(format!(
            "The project is not trusted, so {} is ignored until you start {DEFAULT_APP_NAME} in the project and trust it.",
            path.display()
        ));
    }
    // HTTP servers without an Authorization header may use OAuth.
    let has_authorization = validated
        .as_object()
        .get("headers")
        .and_then(JsonValue::as_object)
        .is_some_and(|headers| {
            headers
                .keys()
                .any(|header| header.eq_ignore_ascii_case("authorization"))
        });
    let may_need_sign_in = validated.url().is_some() && !has_authorization;
    log(format!(
        "Check it with: {DEFAULT_APP_NAME} mcp list{}",
        if may_need_sign_in {
            format!(". If it requires sign-in: {DEFAULT_APP_NAME} mcp login {name}")
        } else {
            String::new()
        }
    ));
    0
}

/// `remove <server> [-l]`.
fn remove(
    args: &[String],
    project_config: &Path,
    options: &McpCommandOptions,
    log: &dyn Fn(String),
    error: &dyn Fn(String),
) -> i32 {
    let Some(parsed) = parse_options(
        args,
        &[("local", OptionKind::Flag)],
        &|line| error(line.to_string()),
        usize::MAX,
    ) else {
        return 1;
    };
    if parsed.positional.is_empty() || parsed.positional.len() > 1 {
        error(format!(
            "Usage: {DEFAULT_APP_NAME} mcp remove <server> [-l]\n{}",
            help_hint(DEFAULT_APP_NAME)
        ));
        return 1;
    }
    let name = parsed.positional[0].as_str();
    let project = parsed.has("local");
    let path = if project {
        project_config.to_path_buf()
    } else {
        options.agent_dir.join("mcp.json")
    };
    let scope = if project { "project" } else { "global" };
    let removed = match remove_mcp_server_config(&path, name) {
        Ok(removed) => removed,
        Err(remove_error) => {
            error(format!(
                "Could not update {}: {remove_error}",
                path.display()
            ));
            return 1;
        }
    };
    if removed {
        log(format!(
            "Removed {scope} MCP server \"{name}\" from {}.",
            path.display()
        ));
        return 0;
    }
    let other = load_mcp_config(&McpConfigLoadOptions {
        agent_dir: options.agent_dir.clone(),
        cwd: options.cwd.clone(),
        project_trusted: true,
    })
    .servers
    .into_iter()
    .find(|server| {
        server.name == name
            && server
                .scope
                .is_some_and(|candidate| candidate.as_str() != scope)
    });
    let suffix = other.map_or_else(String::new, |other| {
        let hint = if other.scope == Some(McpConfigScope::Project) {
            "use --local"
        } else {
            "omit --local"
        };
        format!(" It is defined in {}; {hint}.", other.source)
    });
    error(format!(
        "No {scope} MCP server named \"{name}\" in {}.{suffix}",
        path.display()
    ));
    1
}

/// One server's `list` report.
struct ServerReport {
    name: String,
    scope: String,
    source: String,
    override_path: Option<String>,
    enabled: bool,
    exposure: String,
    transport: String,
    auth_provider: Option<String>,
    state: String,
    tools: Vec<String>,
    /// Tools whose exposure differs from the server's, in tool order.
    tool_exposure: JsonObject,
    resources: bool,
    error: Option<String>,
}

impl ServerReport {
    /// The report as the object `list --json` prints.
    fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        object.insert("name", self.name.as_str());
        object.insert("scope", self.scope.as_str());
        object.insert("source", self.source.as_str());
        if let Some(override_path) = &self.override_path {
            object.insert("override", override_path.as_str());
        }
        object.insert("enabled", self.enabled);
        object.insert("exposure", self.exposure.as_str());
        object.insert("transport", self.transport.as_str());
        if let Some(auth_provider) = &self.auth_provider {
            object.insert("authProvider", auth_provider.as_str());
        }
        object.insert("state", self.state.as_str());
        object.insert(
            "tools",
            JsonValue::Array(
                self.tools
                    .iter()
                    .map(|tool| JsonValue::from(tool.as_str()))
                    .collect(),
            ),
        );
        if !self.tool_exposure.is_empty() {
            object.insert("toolExposure", self.tool_exposure.clone());
        }
        if self.resources {
            object.insert("resources", true);
        }
        if let Some(error) = &self.error {
            object.insert("error", error.as_str());
        }
        JsonValue::Object(object)
    }
}

/// `list [--json]`.
#[allow(clippy::too_many_arguments)]
async fn list(
    loaded: &LoadedMcpConfig,
    json: bool,
    untrusted_note: Option<&str>,
    options: &McpCommandOptions,
    credentials: Arc<McpOAuthCredentialStore>,
    provider_token: ProviderTokenReader,
    log: &dyn Fn(String),
    error: &dyn Fn(String),
) -> i32 {
    let mut tasks: tokio::task::JoinSet<(usize, ServerReport)> = tokio::task::JoinSet::new();
    for (index, entry) in loaded.servers.iter().enumerate() {
        let entry = entry.clone();
        let options = options.clone();
        let credentials = Arc::clone(&credentials);
        let provider_token = provider_token.clone();
        tasks.spawn(async move {
            let report = report_server(&entry, &options, credentials, provider_token).await;
            (index, report)
        });
    }
    let mut reports: Vec<Option<ServerReport>> = loaded.servers.iter().map(|_| None).collect();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((index, report)) => reports[index] = Some(report),
            Err(join_error) => {
                error(format!("Could not check an MCP server: {join_error}"));
            }
        }
    }
    let reports: Vec<ServerReport> = reports.into_iter().flatten().collect();

    let failed = !loaded.errors.is_empty()
        || reports
            .iter()
            .any(|report| report.enabled && report.state != "connected");

    if json {
        let mut root = JsonObject::new();
        root.insert(
            "servers",
            JsonValue::Array(reports.iter().map(ServerReport::to_json).collect()),
        );
        root.insert(
            "errors",
            JsonValue::Array(
                loaded
                    .errors
                    .iter()
                    .map(|line| JsonValue::from(line.as_str()))
                    .collect(),
            ),
        );
        if let Some(note) = untrusted_note {
            root.insert("note", note);
        }
        log(to_json_pretty_text(&JsonValue::Object(root)));
        return if failed { 1 } else { 0 };
    }

    if reports.is_empty() && loaded.errors.is_empty() {
        log(format!(
            "No MCP servers configured. Add them to {} or .dpi/mcp.json.",
            options.agent_dir.join("mcp.json").display()
        ));
    }
    for report in &reports {
        let state = if report.state == "connected" {
            let count = report.tools.len();
            format!(
                "connected, {count} tool{}",
                if count == 1 { "" } else { "s" }
            )
        } else if report.state == "needs-auth" {
            "needs sign-in".to_string()
        } else {
            report.state.clone()
        };
        log(format!(
            "{}: {state} ({}, {})",
            report.name, report.exposure, report.scope
        ));
        log(format!("  {}", report.transport));
        if let Some(override_path) = &report.override_path {
            log(format!("  project override: {override_path}"));
        }
        if report.state == "needs-auth" {
            log(report.auth_provider.as_ref().map_or_else(
                || {
                    format!(
                        "  sign in with: {DEFAULT_APP_NAME} mcp login {}",
                        report.name
                    )
                },
                |provider| format!("  sign in with: /login {provider} in {DEFAULT_APP_NAME}"),
            ));
        }
        if !report.tools.is_empty() {
            let tools: Vec<String> = report
                .tools
                .iter()
                .map(
                    |tool| match report.tool_exposure.get(tool).and_then(JsonValue::as_str) {
                        Some(exposure) => format!("{tool} [{exposure}]"),
                        None => tool.clone(),
                    },
                )
                .collect();
            log(format!("  tools: {}", tools.join(", ")));
        }
        if report.resources {
            log("  offers resources".to_string());
        }
        if let Some(report_error) = &report.error {
            log(format!("  {}", report_error.replace('\n', "\n  ")));
        }
    }
    for config_error in &loaded.errors {
        log(format!("config error: {config_error}"));
    }
    if let Some(note) = untrusted_note {
        log(note.to_string());
    }
    if failed { 1 } else { 0 }
}

/// Checks one server: its configured fields, then a live connection.
async fn report_server(
    entry: &McpServerEntry,
    options: &McpCommandOptions,
    credentials: Arc<McpOAuthCredentialStore>,
    provider_token: ProviderTokenReader,
) -> ServerReport {
    let auth_provider = entry.config.auth_provider().map(str::to_owned);
    let mut report = ServerReport {
        name: entry.name.clone(),
        scope: entry
            .scope
            .map_or("global", McpConfigScope::as_str)
            .to_string(),
        source: entry.source.clone(),
        override_path: entry.overridden_by.clone(),
        enabled: entry
            .config
            .as_object()
            .get("enabled")
            .and_then(JsonValue::as_bool)
            != Some(false),
        exposure: entry.config.exposure().as_str().to_string(),
        transport: describe_transport(entry),
        auth_provider,
        state: "disabled".to_string(),
        tools: Vec::new(),
        tool_exposure: JsonObject::new(),
        resources: false,
        error: None,
    };
    if !report.enabled {
        return report;
    }
    let connection = create_connection(entry, options, credentials, provider_token);
    // The connection records the state and error.
    let _ = connection.get_client().await;
    report.state = connection.state().as_str().to_string();
    report.tools = connection
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for tool in &report.tools {
        let exposure = get_mcp_tool_exposure(&entry.config, tool);
        if exposure.as_str() != report.exposure {
            report
                .tool_exposure
                .insert(tool.as_str(), exposure.as_str());
        }
    }
    report.resources = connection.has_resources();
    if connection.state() != ServerState::Connected {
        report.error = connection.error();
    }
    connection.close().await;
    report
}

/// The server's transport as `list` prints it: its URL, or its command line.
fn describe_transport(entry: &McpServerEntry) -> String {
    if let Some(url) = entry.config.url() {
        return url.to_string();
    }
    let object = entry.config.as_object();
    let mut parts = vec![
        object
            .get("command")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string(),
    ];
    if let Some(args) = object.get("args").and_then(JsonValue::as_array) {
        parts.extend(
            args.iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_string),
        );
    }
    parts.join(" ")
}

/// One configured server's live connection, as `list` and `login` build it.
fn create_connection(
    entry: &McpServerEntry,
    options: &McpCommandOptions,
    credentials: Arc<McpOAuthCredentialStore>,
    provider_token: ProviderTokenReader,
) -> Arc<McpServerConnection> {
    let create_transport: McpTransportFactory = Arc::new(create_default_transport);
    McpServerConnection::new(McpServerConnectionOptions {
        entry: entry.clone(),
        cwd: options.cwd.clone(),
        client_version: crate::config::PackageInfo::defaults().version,
        create_transport,
        credentials,
        provider_token: Some(provider_token),
        callbacks: McpServerConnectionCallbacks {
            on_tools: Arc::new(|_| {}),
            on_change: None,
            log: Some(Arc::new(McpServerLog::new(
                options.agent_dir.join("mcp.log"),
            ))),
        },
    })
}

/// Reads provider tokens from the agent directory's `auth.json`.
///
/// Resolves a `!command`/`${VAR}` api key the way a store read does, and returns an OAuth access
/// token only while it is unexpired: a refresh needs the provider's `OAuthAuth`, which the CLI has
/// no generated provider table for. The deviation is stated at the top of this file.
fn create_provider_token_reader(agent_dir: &Path) -> ProviderTokenReader {
    let auth_path = agent_dir.join("auth.json");
    Arc::new(move |provider: &str| {
        let credential =
            read_stored_credential(provider, Some(auth_path.to_string_lossy().as_ref()));
        let token = credential.and_then(|credential| match credential {
            dpi_ai::auth::Credential::ApiKey { key, .. } => key.and_then(|key| {
                crate::resolve_config_value::resolve_config_value_or_throw(
                    &key,
                    &format!("auth.json credential for \"{provider}\""),
                    None,
                )
                .ok()
            }),
            dpi_ai::auth::Credential::OAuth {
                access, expires, ..
            } => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_millis() as f64)
                    .unwrap_or_default();
                (expires.get() > now).then_some(access)
            }
        });
        Box::pin(std::future::ready(token)) as Pin<Box<dyn Future<Output = Option<String>> + Send>>
    })
}

/// The state store dpi-mcp's provider takes, over the MCP credential store's server handle.
struct ProviderStateStore(Arc<dyn McpOAuthServerStore>);

#[async_trait]
impl McpOAuthStateStore for ProviderStateStore {
    async fn load(&self) -> Result<Option<dpi_mcp::oauth::flow::OAuthState>, McpError> {
        self.0.load().await
    }

    async fn save(&self, state: dpi_mcp::oauth::flow::OAuthState) -> Result<(), McpError> {
        self.0.save(state).await
    }
}

/// How a sign-in ended before it signed in.
enum SignInFailure {
    /// The timeout elapsed, the user cancelled, or the prompt was empty.
    Cancelled,
    /// The authorization server or the code exchange failed.
    Failed(String),
}

/// The result of waiting for the browser or the paste prompt.
enum RedirectSource {
    /// The browser reached the loopback callback, carrying the code.
    Browser(String),
    /// The user pasted a redirect URL.
    Pasted(String),
    /// The user cancelled, or the server closed without a callback.
    Cancelled,
    /// The callback server or the authorization server reported a failure.
    Failed(String),
}

/// `login <server> [--timeout <seconds>]`.
///
/// Returns the exit code; the caller closes the connection.
#[allow(clippy::too_many_arguments)]
async fn login(
    entry: &McpServerEntry,
    connection: &Arc<McpServerConnection>,
    url: &str,
    timeout_ms: f64,
    options: &McpCommandOptions,
    credentials: Arc<McpOAuthCredentialStore>,
    log: &(dyn Fn(String) + Sync),
    error: &(dyn Fn(String) + Sync),
) -> i32 {
    let name = &entry.name;
    // Connecting first answers whether a sign-in is needed and records the server's challenge.
    match connection.get_client().await {
        Ok(_) => {
            log(format!(
                "Already signed in to MCP server \"{name}\" ({} tools).",
                connection.tools().len()
            ));
            return 0;
        }
        Err(_) => {
            if connection.state() != ServerState::NeedsAuth {
                error(format!(
                    "MCP server \"{name}\" failed to connect: {}",
                    connection
                        .error()
                        .unwrap_or_else(|| "unknown error".to_string())
                ));
                return 1;
            }
        }
    }

    let open_url = options
        .open_url
        .clone()
        .unwrap_or_else(|| Arc::new(open_browser) as Arc<dyn Fn(&str) + Send + Sync>);
    let interactive =
        std::io::IsTerminal::is_terminal(&std::io::stdin()) && options.open_url.is_none();
    let settings = match connection.oauth_settings() {
        Ok(settings) => settings,
        Err(settings_error) => {
            error(format!(
                "Sign-in to MCP server \"{name}\" failed: {settings_error}"
            ));
            return 1;
        }
    };
    let challenge = connection.challenge();
    let sign_in = sign_in(
        entry,
        url,
        &settings,
        challenge.as_ref(),
        timeout_ms,
        options,
        credentials,
        open_url,
        interactive,
        log,
    )
    .await;
    if let Err(failure) = sign_in {
        match failure {
            SignInFailure::Cancelled => error(format!(
                "Sign-in to MCP server \"{name}\" was cancelled or not completed within {} seconds.",
                (timeout_ms / 1000.0).round() as i64
            )),
            SignInFailure::Failed(message) => {
                error(format!(
                    "Sign-in to MCP server \"{name}\" failed: {message}"
                ));
            }
        }
        return 1;
    }

    connection.clear_challenge();
    if let Err(connect_error) = connection.reconnect().await {
        error(format!("Signed in, but {connect_error}"));
        return 1;
    }
    log(format!(
        "Signed in to MCP server \"{name}\" ({} tools).",
        connection.tools().len()
    ));
    0
}

/// The browser step: bind loopback, run the flow, wait for the callback or a pasted URL, exchange.
#[allow(clippy::too_many_arguments)]
async fn sign_in(
    entry: &McpServerEntry,
    url: &str,
    settings: &McpOAuthSettings,
    challenge: Option<&dpi_mcp::oauth::types::OAuthChallenge>,
    timeout_ms: f64,
    options: &McpCommandOptions,
    credentials: Arc<McpOAuthCredentialStore>,
    open_url: Arc<dyn Fn(&str) + Send + Sync>,
    interactive: bool,
    log: &(dyn Fn(String) + Sync),
) -> Result<(), SignInFailure> {
    let callback = match start_callback_server(settings).await {
        Ok(callback) => callback,
        Err(message) => return Err(SignInFailure::Failed(message)),
    };
    let result = sign_in_with_callback(
        entry,
        url,
        settings,
        challenge,
        timeout_ms,
        options,
        credentials,
        open_url,
        interactive,
        log,
        &callback,
    )
    .await;
    // Stops the accept loop on every path; `cancel()` inside only settles a pending wait.
    callback.close();
    result
}

/// The flow after the loopback listener is bound, so every return still closes the server.
#[allow(clippy::too_many_arguments)]
async fn sign_in_with_callback(
    entry: &McpServerEntry,
    url: &str,
    settings: &McpOAuthSettings,
    challenge: Option<&dpi_mcp::oauth::types::OAuthChallenge>,
    timeout_ms: f64,
    options: &McpCommandOptions,
    credentials: Arc<McpOAuthCredentialStore>,
    open_url: Arc<dyn Fn(&str) + Send + Sync>,
    interactive: bool,
    log: &(dyn Fn(String) + Sync),
    callback: &dpi_ai::oauth::callback_server::OAuthCallbackServer<String>,
) -> Result<(), SignInFailure> {
    let name = &entry.name;
    let store = credentials.for_server(name, url);
    let fetch: Arc<dyn dpi_mcp::McpFetch> = Arc::new(ReqwestFetch::new());
    let authorization_url: Arc<Mutex<Option<url::Url>>> = Arc::new(Mutex::new(None));
    let redirect_url = fixed_redirect_url(settings).unwrap_or_else(|| callback.redirect_uri());

    let provider = Arc::new(McpOAuthProvider::new(McpOAuthProviderOptions {
        server_url: url::Url::parse(url)
            .map_err(|_| SignInFailure::Failed("invalid MCP server URL".to_string()))?,
        redirect_url: redirect_url.clone(),
        client_metadata: OAuthClientMetadata {
            redirect_uris: vec![redirect_url.clone()],
            grant_types: Some(vec![
                "authorization_code".to_string(),
                "refresh_token".to_string(),
            ]),
            response_types: Some(vec!["code".to_string()]),
            client_name: Some(
                settings
                    .client_name
                    .clone()
                    .unwrap_or_else(|| DEFAULT_APP_NAME.to_string()),
            ),
            ..OAuthClientMetadata::default()
        },
        client_metadata_document: None,
        client_id: settings.client_id.clone(),
        client_secret: settings.client_secret.clone(),
        store: Some(Arc::new(ProviderStateStore(Arc::clone(&store)))),
        on_redirect: capture_redirect(Arc::clone(&authorization_url)),
    }));
    let state = match provider.oauth_state().await {
        Ok(state) => state,
        Err(provider_error) => return Err(SignInFailure::Failed(provider_error.message())),
    };

    let scope = merge_scopes(&[
        settings.scope.as_deref(),
        challenge.and_then(|challenge| challenge.scope.as_deref()),
    ]);
    let flow = OAuthFlowOptions {
        server_url: Some(url.to_string()),
        scope,
        resource_metadata_url: challenge
            .and_then(|challenge| challenge.resource_metadata_url.clone()),
        authorization_server_metadata_url: settings
            .auth_server_metadata_url
            .as_deref()
            .and_then(|metadata_url| url::Url::parse(metadata_url).ok()),
        fetch: Some(Arc::clone(&fetch)),
        ..OAuthFlowOptions::default()
    };
    match authorize_mcp(provider.as_ref(), &flow).await {
        // A refresh answered the sign-in; the original's `startMcpSignIn` returns early too.
        Ok(OAuthFlowResult::Authorized) => return Ok(()),
        Ok(OAuthFlowResult::Redirect) => {}
        Err(flow_error) => return Err(SignInFailure::Failed(flow_error.message())),
    }
    let authorization = authorization_url
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .ok_or_else(|| {
            SignInFailure::Failed("OAuth flow did not produce an authorization URL".to_string())
        })?;

    log(format!(
        "Sign in to MCP server \"{name}\" in your browser:\n{authorization}"
    ));
    open_url(authorization.as_str());

    let redirect_of_authorization = authorization
        .query_pairs()
        .find(|(name, _)| name == "redirect_uri")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_else(|| redirect_url.clone());
    let requested_scope = authorization
        .query_pairs()
        .find(|(name, _)| name == "scope")
        .map(|(_, value)| value.into_owned());

    let source = match tokio::time::timeout(
        Duration::from_millis(timeout_ms.max(0.0) as u64),
        wait_for_redirect(callback, options, interactive),
    )
    .await
    {
        Ok(source) => source,
        Err(_) => {
            callback.cancel();
            return Err(SignInFailure::Cancelled);
        }
    };
    let response = match source {
        RedirectSource::Browser(code) => dpi_mcp::oauth::flow::OAuthCallback {
            code,
            state: state.clone(),
            iss: None,
        },
        RedirectSource::Pasted(input) => {
            match pasted_response(&input, &redirect_of_authorization, &state) {
                Ok(response) => response,
                Err(message) => return Err(SignInFailure::Failed(message)),
            }
        }
        RedirectSource::Cancelled => {
            callback.cancel();
            return Err(SignInFailure::Cancelled);
        }
        RedirectSource::Failed(message) => {
            callback.cancel();
            return Err(SignInFailure::Failed(message));
        }
    };

    let exchange = OAuthFlowOptions {
        server_url: Some(url.to_string()),
        authorization_code: Some(response.code),
        iss: response.iss,
        scope: requested_scope,
        authorization_redirect_url: Some(redirect_of_authorization),
        resource_metadata_url: challenge
            .and_then(|challenge| challenge.resource_metadata_url.clone()),
        authorization_server_metadata_url: settings
            .auth_server_metadata_url
            .as_deref()
            .and_then(|metadata_url| url::Url::parse(metadata_url).ok()),
        fetch: Some(fetch),
        ..OAuthFlowOptions::default()
    };
    let exchange_result = authorize_mcp(provider.as_ref(), &exchange).await;
    match exchange_result {
        Ok(_) => Ok(()),
        Err(exchange_error) => Err(SignInFailure::Failed(exchange_error.message())),
    }
}

/// Waits for the loopback callback, or for a pasted redirect URL on a terminal.
async fn wait_for_redirect(
    callback: &dpi_ai::oauth::callback_server::OAuthCallbackServer<String>,
    options: &McpCommandOptions,
    interactive: bool,
) -> RedirectSource {
    let wait = async {
        match callback.wait(None).await {
            Ok(Some(code)) => RedirectSource::Browser(code),
            Ok(None) => RedirectSource::Cancelled,
            Err(wait_error) => RedirectSource::Failed(wait_error.message),
        }
    };
    if !interactive {
        return wait.await;
    }
    let prompt = options
        .prompt_for_redirect_url
        .clone()
        .unwrap_or_else(|| Arc::new(stdin_redirect_prompt) as RedirectUrlPrompt);
    tokio::select! {
        source = wait => source,
        input = (*prompt)() => match input {
            Some(input) if !input.trim().is_empty() => RedirectSource::Pasted(input),
            _ => RedirectSource::Cancelled,
        },
    }
}

/// Reads one line from stdin on a blocking thread; EOF is a cancellation.
fn stdin_redirect_prompt() -> Pin<Box<dyn Future<Output = Option<String>> + Send>> {
    Box::pin(async {
        eprint!("If the browser cannot reach this machine, paste the URL it was redirected to: ");
        tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            match std::io::stdin().read_line(&mut line) {
                Ok(0) | Err(_) => None,
                Ok(_) => Some(line),
            }
        })
        .await
        .ok()
        .flatten()
    })
}

/// The response in a redirect URL the user pasted, `responseFromRedirectUrl`.
///
/// Fails when the URL is not on the sign-in's redirect URI, carries another `state`, or reports an
/// error.
fn pasted_response(
    input: &str,
    redirect_url: &str,
    expected_state: &str,
) -> Result<dpi_mcp::oauth::flow::OAuthCallback, String> {
    let url = url::Url::parse(input.trim())
        .map_err(|_| "Expected the full redirect URL from the browser address bar".to_string())?;
    let expected =
        url::Url::parse(redirect_url).map_err(|_| "invalid OAuth redirect URL".to_string())?;
    // A server-specific redirect URI tells authorization servers apart, so it must match exactly.
    if url.origin() != expected.origin() || url.path() != expected.path() {
        return Err("The redirect URL does not match this sign-in's redirect URI".to_string());
    }
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    if let Some(error) = param("error") {
        return Err(param("error_description").unwrap_or(error));
    }
    if param("state").as_deref() != Some(expected_state) {
        return Err("The redirect URL belongs to a different sign-in".to_string());
    }
    let Some(code) = param("code") else {
        return Err("The redirect URL does not contain an authorization code".to_string());
    };
    Ok(dpi_mcp::oauth::flow::OAuthCallback {
        code,
        state: expected_state.to_string(),
        iss: param("iss"),
    })
}

/// Binds the loopback callback server at the configured callback URL's host, port and path.
async fn start_callback_server(
    settings: &McpOAuthSettings,
) -> Result<dpi_ai::oauth::callback_server::OAuthCallbackServer<String>, String> {
    let configured = settings
        .callback_url
        .clone()
        .unwrap_or_else(|| "http://127.0.0.1/callback".to_string());
    let parsed = url::Url::parse(&configured)
        .map_err(|_| format!("invalid oauth.callbackUrl {configured}"))?;
    let host = parsed.host_str().unwrap_or("127.0.0.1").to_string();
    // `localhost` is served on 127.0.0.1; browsers fall back to it when ::1 refuses.
    let listen_host = if host == "localhost" {
        "127.0.0.1".to_string()
    } else {
        host.clone()
    };
    let port = parsed.port().or(settings.callback_port).unwrap_or(0);
    let path = if parsed.path().is_empty() {
        "/callback".to_string()
    } else {
        parsed.path().to_string()
    };
    let context = dpi_ai::oauth::runtime::OAuthContext::new(Arc::new(ReqwestClient::new()));
    let options = OAuthCallbackServerOptions {
        provider_name: "the MCP server".to_string(),
        host: listen_host,
        port,
        path,
        redirect_host: Some(host),
        // The flow creates its `state` after this server is bound; the exchange still pins the
        // verifier and redirect URI, and a pasted URL is checked against the state directly.
        state: None,
        complete: Arc::new(|code: String| {
            Box::pin(async move { Ok(code) })
                as Pin<Box<dyn Future<Output = Result<String, dpi_ai::auth::ModelsError>> + Send>>
        }),
        timeout_ms: None,
    };
    start_oauth_callback_server(options, &context)
        .await
        .map_err(|error| error.to_string())
}

/// The redirect URI a configured callback fixes, if any.
///
/// A configured URL with a port is sent exactly as written; without one, the configured
/// `callbackPort` fills it in. With neither, the bound callback server's URL is what the
/// authorization request uses, which is `loopbackSettings`' rule.
fn fixed_redirect_url(settings: &McpOAuthSettings) -> Option<String> {
    let configured = settings.callback_url.clone()?;
    let mut url = url::Url::parse(&configured).ok()?;
    if url.port().is_none() {
        let port = settings.callback_port?;
        url.set_port(Some(port)).ok()?;
    }
    Some(url.to_string())
}

/// Merges scope lists, each scope once, in order; `mergeScopes`.
fn merge_scopes(scopes: &[Option<&str>]) -> Option<String> {
    let mut merged: Vec<&str> = Vec::new();
    for scope in scopes.iter().flatten() {
        for item in scope.split_whitespace().filter(|item| !item.is_empty()) {
            if !merged.contains(&item) {
                merged.push(item);
            }
        }
    }
    (!merged.is_empty()).then(|| merged.join(" "))
}

/// The redirect handler that records the authorization URL the flow builds.
fn capture_redirect(slot: Arc<Mutex<Option<url::Url>>>) -> RedirectHandler {
    Arc::new(move |url: &url::Url| {
        *slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(url.clone());
        Ok(())
    })
}

/// What [`sign_in_mcp_server`] needs: the server, its OAuth settings and the user's hooks.
///
/// The extension's `/mcp login` builds this from the connection it already has, so the browser step
/// is the same code `dpi mcp login` runs and the two cannot drift.
pub struct McpSignInOptions {
    /// The configured server, for its name and URL.
    pub entry: McpServerEntry,
    /// The server's URL.
    pub url: String,
    /// The entry's OAuth settings.
    pub settings: McpOAuthSettings,
    /// The challenge that asked for the sign-in, whose scope and resource metadata it uses.
    pub challenge: Option<dpi_mcp::oauth::types::OAuthChallenge>,
    /// The credential store the tokens are written to.
    pub credentials: Arc<McpOAuthCredentialStore>,
    /// How to open the authorization URL.
    pub open_url: Arc<dyn Fn(&str) + Send + Sync>,
    /// How to ask for a redirect URL the browser could not deliver to loopback. `Some` also makes
    /// the flow wait for a pasted URL alongside the callback.
    pub prompt_for_redirect_url: Option<RedirectUrlPrompt>,
    /// How long the sign-in may take, in milliseconds.
    pub timeout_ms: f64,
}

/// Why a sign-in ended without credentials, the original's `McpSignInCancelledError` and failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpSignInError {
    /// The user cancelled, or the time limit passed.
    Cancelled,
    /// The authorization server or the callback server reported a failure.
    Failed(String),
}

/// Runs one server's browser sign-in, `signInMcpServer`.
///
/// A refresh that answers the sign-in returns `Ok(())` without a browser, as the original does.
///
/// # Errors
///
/// [`McpSignInError::Cancelled`] when the user cancels or the time limit passes, and
/// [`McpSignInError::Failed`] with the reason the flow could not finish.
pub async fn sign_in_mcp_server(options: McpSignInOptions) -> Result<(), McpSignInError> {
    let interactive = options.prompt_for_redirect_url.is_some();
    let mut command = McpCommandOptions::new(PathBuf::new(), PathBuf::new());
    command.open_url = Some(Arc::clone(&options.open_url));
    command.prompt_for_redirect_url = options.prompt_for_redirect_url.clone();
    sign_in(
        &options.entry,
        &options.url,
        &options.settings,
        options.challenge.as_ref(),
        options.timeout_ms,
        &command,
        options.credentials,
        options.open_url,
        interactive,
        &|_| {},
    )
    .await
    .map_err(|failure| match failure {
        SignInFailure::Cancelled => McpSignInError::Cancelled,
        SignInFailure::Failed(message) => McpSignInError::Failed(message),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_distance_counts_insertions_deletions_and_substitutions() {
        assert_eq!(edit_distance("docs", "docs"), 0);
        assert_eq!(edit_distance("docs", "doc"), 1);
        assert_eq!(edit_distance("docs", "dcos"), 2);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn scopes_merge_in_order_without_duplicates() {
        assert_eq!(
            merge_scopes(&[Some("a b"), Some("b c")]).as_deref(),
            Some("a b c")
        );
        assert_eq!(merge_scopes(&[None, None]), None);
    }

    #[test]
    fn a_pasted_redirect_url_is_checked_against_the_sign_in() {
        let redirect = "http://127.0.0.1:4321/callback";
        let response = pasted_response(
            "http://127.0.0.1:4321/callback?code=abc&state=xyz",
            redirect,
            "xyz",
        )
        .expect("a matching redirect");
        assert_eq!(response.code, "abc");
        assert_eq!(response.state, "xyz");
        assert!(
            pasted_response(
                "http://127.0.0.1:4321/other?code=abc&state=xyz",
                redirect,
                "xyz"
            )
            .is_err()
        );
        assert!(
            pasted_response(
                "http://127.0.0.1:4321/callback?code=abc&state=no",
                redirect,
                "xyz"
            )
            .is_err()
        );
        assert!(pasted_response("not a url", redirect, "xyz").is_err());
    }
}
