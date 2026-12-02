// The `mcpServers` configuration shape that MCP clients share, ported from `config.ts`.
//
// Configuration files are a trust boundary, so every field is checked structurally: this module is
// the place where untyped JSON becomes something the rest of the client may rely on. Fields the
// validator does not know stay in the returned config, typed as JSON, for the application to check
// afterwards - `shared`, `runOn`, and anything else an app adds.
//
// The error strings are part of the contract: applications print them, and dpi's tests assert them,
// so they are reproduced exactly, including which field is reported first.

use serde_json::{Map, Value};
use url::Url;

use crate::js_string::trim;

/// Server names are letters, digits, `_` and `-`, which tool names and namespaces are built from.
fn is_valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        })
}

/// A validated server entry, tagged with its transport, or why it is invalid.
///
/// The config is the entry as given: fields the validator does not know are kept, unchecked, for the
/// caller. `stdio` and `http` carry the same JSON either way; the tag is what the diff is about.
#[derive(Clone, Debug, PartialEq)]
pub enum McpServerConfigResult {
    Stdio(Map<String, Value>),
    Http(Map<String, Value>),
    Invalid { error: String },
}

impl McpServerConfigResult {
    /// The config, for a valid entry.
    pub fn config(&self) -> Option<&Map<String, Value>> {
        match self {
            Self::Stdio(config) | Self::Http(config) => Some(config),
            Self::Invalid { .. } => None,
        }
    }

    /// The error, for an invalid entry.
    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Invalid { error } => Some(error),
            _ => None,
        }
    }

    /// The transport, `"stdio"`, `"http"`, or `"invalid"`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Stdio(_) => "stdio",
            Self::Http(_) => "http",
            Self::Invalid { .. } => "invalid",
        }
    }
}

/// An application's check of the redirect URI its Client ID Metadata Documents list.
pub type MetadataDocumentCheck<'a> = &'a dyn Fn(Option<&str>) -> Option<String>;

/// What the application adds to the validation of server entries.
#[derive(Default)]
pub struct McpServerConfigOptions<'a> {
    /// Checks the `oauth.callbackUrl` (absent: none configured) of an entry with
    /// `oauth.clientRegistration: "cimd"`: the application's Client ID Metadata Documents must list
    /// it. Returns an error message. Without this check, `"cimd"` is refused.
    pub check_metadata_document_callback: Option<MetadataDocumentCheck<'a>>,
}

/// Validate one entry of the `mcpServers` shape.
pub fn validate_mcp_server_config(
    name: &str,
    raw: &Value,
    options: &McpServerConfigOptions<'_>,
) -> McpServerConfigResult {
    let invalid = |error: String| McpServerConfigResult::Invalid { error };
    if !is_valid_server_name(name) {
        return invalid(format!(
            "invalid server name \"{name}\" (use letters, digits, \"_\" and \"-\")"
        ));
    }
    let Some(entry) = raw.as_object() else {
        return invalid(format!("server \"{name}\" must be an object"));
    };
    if let Some(fields_error) = validate_base_fields(entry) {
        return invalid(format!("server \"{name}\": {fields_error}"));
    }
    let kind = entry.get("type");
    let url = entry.get("url");
    let command = entry.get("command");
    if kind.and_then(Value::as_str) == Some("sse") {
        return invalid(format!(
            "server \"{name}\": legacy SSE transport is not supported; use the streamable HTTP URL"
        ));
    }
    // The original's casts hold because the fields were checked one by one.
    let url_is_http_kind = matches!(
        kind.and_then(Value::as_str),
        None | Some("http") | Some("streamable-http")
    );
    if let Some(url) = url.and_then(Value::as_str) {
        if url_is_http_kind {
            if let Some(error) = validate_http_fields(entry, url, options) {
                return invalid(format!("server \"{name}\": {error}"));
            }
            return McpServerConfigResult::Http(entry.clone());
        }
    }
    let command_is_stdio = matches!(kind.and_then(Value::as_str), None | Some("stdio"));
    if command.and_then(Value::as_str).is_some() && command_is_stdio {
        if let Some(error) = validate_stdio_fields(entry) {
            return invalid(format!("server \"{name}\": {error}"));
        }
        return McpServerConfigResult::Stdio(entry.clone());
    }
    invalid(format!(
        "server \"{name}\" needs either \"command\" (stdio) or \"url\" (streamable HTTP)"
    ))
}

fn validate_base_fields(entry: &Map<String, Value>) -> Option<String> {
    if let Some(enabled) = entry.get("enabled") {
        if !enabled.is_boolean() {
            return Some("enabled must be a boolean".into());
        }
    }
    if let Some(description) = entry.get("description") {
        if !description.is_string() {
            return Some("description must be a string".into());
        }
    }
    if let Some(timeout) = entry.get("timeout") {
        // `typeof timeout !== "number" || !(timeout > 0)`: NaN and 0 both fail.
        let positive = timeout.as_f64().is_some_and(|seconds| seconds > 0.0);
        if !positive {
            return Some("timeout must be a positive number of seconds".into());
        }
    }
    None
}

fn validate_http_fields(
    entry: &Map<String, Value>,
    url: &str,
    options: &McpServerConfigOptions<'_>,
) -> Option<String> {
    let parsed = Url::parse(url)
        .ok()
        .filter(|parsed| matches!(parsed.scheme(), "http" | "https"));
    if parsed.is_none() {
        return Some("url must be an http or https URL".into());
    }
    if let Some(headers) = entry.get("headers") {
        if !is_string_record(headers) {
            return Some("headers must map names to strings".into());
        }
    }
    validate_oauth(entry.get("oauth"), options)
}

fn validate_stdio_fields(entry: &Map<String, Value>) -> Option<String> {
    if let Some(args) = entry.get("args") {
        let valid = args
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string));
        if !valid {
            return Some("args must be an array of strings".into());
        }
    }
    if let Some(env) = entry.get("env") {
        if !is_string_record(env) {
            return Some("env must map names to strings".into());
        }
    }
    if let Some(cwd) = entry.get("cwd") {
        if !cwd.is_string() {
            return Some("cwd must be a string".into());
        }
    }
    None
}

fn is_string_record(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|object| object.values().all(Value::is_string))
}

const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// `URL.hostname` of a parsed URL, in the spelling the loopback list uses (`[::1]` keeps its
/// brackets, which `Url::host_str` drops).
fn hostname(url: &Url) -> String {
    match url.host() {
        Some(url::Host::Ipv6(address)) => format!("[{address}]"),
        Some(host) => host.to_string(),
        None => String::new(),
    }
}

fn validate_oauth(value: Option<&Value>, options: &McpServerConfigOptions<'_>) -> Option<String> {
    let value = value?;
    let Some(oauth) = value.as_object() else {
        return Some("oauth must be an object".into());
    };
    if oauth
        .get("clientId")
        .is_some_and(|value| !value.is_string())
    {
        return Some("oauth.clientId must be a string".into());
    }
    if oauth
        .get("clientSecret")
        .is_some_and(|value| !value.is_string())
    {
        return Some("oauth.clientSecret must be a string".into());
    }
    let port = oauth.get("callbackPort");
    if let Some(port) = port {
        let valid = port
            .as_f64()
            .filter(|value| value.fract() == 0.0)
            .is_some_and(|value| (1.0..=65535.0).contains(&value));
        if !valid {
            return Some("oauth.callbackPort must be a port number".into());
        }
    }
    let port = port.and_then(Value::as_f64).map(|value| value as u64);
    if let Some(callback_url) = oauth.get("callbackUrl") {
        let callback_url = callback_url
            .as_str()
            .filter(|text| is_loopback_redirect_uri(text));
        let Some(callback_url) = callback_url else {
            return Some(
                "oauth.callbackUrl must be an http URI on localhost, 127.0.0.1, or [::1] without query or fragment"
                    .into(),
            );
        };
        let url_port = Url::parse(callback_url)
            .ok()
            .and_then(|parsed| parsed.port());
        if let (Some(url_port), Some(port)) = (url_port, port) {
            if u64::from(url_port) != port {
                return Some(
                    "oauth.callbackUrl and oauth.callbackPort name different ports".into(),
                );
            }
        }
    }
    if oauth.get("scope").is_some_and(|value| !value.is_string()) {
        return Some("oauth.scope must be a string".into());
    }
    if let Some(client_name) = oauth.get("clientName") {
        // `typeof value !== "string" || !value.trim()`
        let valid = client_name
            .as_str()
            .is_some_and(|text| !trim(text).is_empty());
        if !valid {
            return Some("oauth.clientName must be a non-empty string".into());
        }
    }
    let registration = oauth.get("clientRegistration").and_then(Value::as_str);
    if let Some(registration) = registration {
        if registration != "auto" && registration != "dcr" {
            if registration != "cimd" {
                return Some(
                    "oauth.clientRegistration must be \"auto\", \"dcr\", or \"cimd\"".into(),
                );
            }
            if oauth.contains_key("clientId") || oauth.contains_key("clientName") {
                return Some(
                    "oauth.clientRegistration \"cimd\" cannot be combined with oauth.clientId or oauth.clientName"
                        .into(),
                );
            }
            let Some(check) = options.check_metadata_document_callback else {
                return Some(
                    "oauth.clientRegistration \"cimd\" is not supported: there are no Client ID Metadata Documents"
                        .into(),
                );
            };
            let callback = oauth.get("callbackUrl").and_then(Value::as_str);
            if let Some(error) = check(callback) {
                return Some(error);
            }
        }
    }
    if let Some(metadata_url) = oauth.get("authServerMetadataUrl") {
        let parsed = match metadata_url.as_str() {
            Some(text) => Url::parse(text).ok(),
            None => None,
        };
        let valid = parsed.as_ref().is_some_and(|url| {
            url.scheme() == "https"
                || (url.scheme() == "http" && LOOPBACK_HOSTS.contains(&hostname(url).as_str()))
        });
        if !valid {
            return Some(
                "oauth.authServerMetadataUrl must be an https URL, or http on localhost, 127.0.0.1, or [::1]"
                    .into(),
            );
        }
    }
    None
}

/// Whether a redirect URI can be served by a loopback callback server: `http`, a loopback host, and
/// no query or fragment.
fn is_loopback_redirect_uri(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    url.scheme() == "http"
        && LOOPBACK_HOSTS.contains(&hostname(&url).as_str())
        && url.query().is_none()
        && url.fragment().is_none()
}

/// Whether an entry overrides a server defined elsewhere instead of defining one: it has no
/// `command`, `url` or `type`.
///
/// Applications let a less trusted file (a project's) override a few fields, such as `enabled`, of a
/// server a trusted file defines; which fields is theirs to decide.
pub fn is_mcp_server_override(entry: &Map<String, Value>) -> bool {
    !entry.contains_key("command") && !entry.contains_key("url") && !entry.contains_key("type")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_of(result: McpServerConfigResult) -> String {
        result.error().unwrap_or_default().to_string()
    }

    #[test]
    fn valid_entries_keep_every_field_they_were_given() {
        let stdio = serde_json::json!({
            "command": "npx", "args": ["-y", "server"], "env": {"A": "1"}, "cwd": "sub", "enabled": false,
        });
        assert_eq!(
            validate_mcp_server_config("files", &stdio, &McpServerConfigOptions::default()).kind(),
            "stdio"
        );
        let result =
            validate_mcp_server_config("files", &stdio, &McpServerConfigOptions::default());
        assert_eq!(result.config(), stdio.as_object());

        let http = serde_json::json!({
            "url": "https://example.com/mcp",
            "headers": {"Authorization": "Bearer token"},
            "oauth": {"clientId": "id", "callbackPort": 8080, "scope": "read"},
            "timeout": 30,
            "description": "Docs",
        });
        let result = validate_mcp_server_config("docs", &http, &McpServerConfigOptions::default());
        assert_eq!(result.kind(), "http");
        assert_eq!(result.config(), http.as_object());
        for kind in ["http", "streamable-http"] {
            let entry = serde_json::json!({"type": kind, "url": "http://localhost:3000/mcp"});
            assert_eq!(
                validate_mcp_server_config("docs", &entry, &McpServerConfigOptions::default())
                    .kind(),
                "http"
            );
        }
    }

    #[test]
    fn the_transport_comes_from_type_url_and_command() {
        let both = serde_json::json!({"url": "https://a.example", "command": "x"});
        assert_eq!(
            validate_mcp_server_config("s", &both, &McpServerConfigOptions::default()).kind(),
            "http"
        );
        let stdio =
            serde_json::json!({"type": "stdio", "url": "https://a.example", "command": "x"});
        assert_eq!(
            validate_mcp_server_config("s", &stdio, &McpServerConfigOptions::default()).kind(),
            "stdio"
        );
        let only_command = serde_json::json!({"type": "http", "command": "x"});
        assert_eq!(
            error_of(validate_mcp_server_config(
                "s",
                &only_command,
                &McpServerConfigOptions::default()
            )),
            "server \"s\" needs either \"command\" (stdio) or \"url\" (streamable HTTP)"
        );
        let sse = serde_json::json!({"type": "sse", "url": "https://a.example/sse"});
        assert_eq!(
            error_of(validate_mcp_server_config(
                "s",
                &sse,
                &McpServerConfigOptions::default()
            )),
            "server \"s\": legacy SSE transport is not supported; use the streamable HTTP URL"
        );
    }

    #[test]
    fn invalid_names_and_fields_report_the_original_messages() {
        let cases: Vec<(&str, Value, &str)> = vec![
            (
                "bad name",
                serde_json::json!({"command": "x"}),
                "invalid server name \"bad name\" (use letters, digits, \"_\" and \"-\")",
            ),
            (
                "s",
                serde_json::json!("npx"),
                "server \"s\" must be an object",
            ),
            ("s", serde_json::json!([]), "server \"s\" must be an object"),
            (
                "s",
                serde_json::json!({"command": "x", "enabled": "yes"}),
                "server \"s\": enabled must be a boolean",
            ),
            (
                "s",
                serde_json::json!({"command": "x", "description": 1}),
                "server \"s\": description must be a string",
            ),
            (
                "s",
                serde_json::json!({"command": "x", "timeout": 0}),
                "server \"s\": timeout must be a positive number of seconds",
            ),
            (
                "s",
                serde_json::json!({"command": "x", "args": "a b"}),
                "server \"s\": args must be an array of strings",
            ),
            (
                "s",
                serde_json::json!({"command": "x", "env": {"A": 1}}),
                "server \"s\": env must map names to strings",
            ),
            (
                "s",
                serde_json::json!({"command": "x", "cwd": 1}),
                "server \"s\": cwd must be a string",
            ),
            (
                "s",
                serde_json::json!({"url": "file:///x"}),
                "server \"s\": url must be an http or https URL",
            ),
            (
                "s",
                serde_json::json!({"url": "not a url"}),
                "server \"s\": url must be an http or https URL",
            ),
            (
                "s",
                serde_json::json!({"url": "https://a.example", "headers": {"A": 1}}),
                "server \"s\": headers must map names to strings",
            ),
            (
                "s",
                serde_json::json!({}),
                "server \"s\" needs either \"command\" (stdio) or \"url\" (streamable HTTP)",
            ),
        ];
        for (name, raw, expected) in cases {
            assert_eq!(
                error_of(validate_mcp_server_config(
                    name,
                    &raw,
                    &McpServerConfigOptions::default()
                )),
                expected
            );
        }
    }

    #[test]
    fn oauth_settings_are_checked_field_by_field() {
        let check = |settings: Value| {
            error_of(validate_mcp_server_config(
                "s",
                &serde_json::json!({"url": "https://a.example", "oauth": settings}),
                &McpServerConfigOptions::default(),
            ))
        };
        assert_eq!(
            check(serde_json::json!("x")),
            "server \"s\": oauth must be an object"
        );
        assert_eq!(
            check(serde_json::json!({"clientId": 1})),
            "server \"s\": oauth.clientId must be a string"
        );
        assert_eq!(
            check(serde_json::json!({"clientSecret": 1})),
            "server \"s\": oauth.clientSecret must be a string"
        );
        assert_eq!(
            check(serde_json::json!({"callbackPort": 70000})),
            "server \"s\": oauth.callbackPort must be a port number"
        );
        assert!(
            check(serde_json::json!({"callbackUrl": "https://localhost/callback"}))
                .contains("oauth.callbackUrl must be an http URI")
        );
        assert!(
            check(serde_json::json!({"callbackUrl": "http://example.com/callback"}))
                .contains("oauth.callbackUrl must be an http URI")
        );
        assert!(
            check(serde_json::json!({"callbackUrl": "http://localhost/callback?x=1"}))
                .contains("oauth.callbackUrl must be an http URI")
        );
        assert_eq!(
            check(serde_json::json!({"callbackUrl": "http://[::1]:8080/cb", "callbackPort": 8080})),
            ""
        );
        assert_eq!(
            check(
                serde_json::json!({"callbackUrl": "http://localhost:8080/cb", "callbackPort": 9090})
            ),
            "server \"s\": oauth.callbackUrl and oauth.callbackPort name different ports"
        );
        assert_eq!(
            check(serde_json::json!({"scope": 1})),
            "server \"s\": oauth.scope must be a string"
        );
        assert_eq!(
            check(serde_json::json!({"clientName": " "})),
            "server \"s\": oauth.clientName must be a non-empty string"
        );
        assert_eq!(
            check(serde_json::json!({"clientRegistration": "x"})),
            "server \"s\": oauth.clientRegistration must be \"auto\", \"dcr\", or \"cimd\""
        );
        assert_eq!(
            check(serde_json::json!({"clientRegistration": "dcr", "clientName": "app"})),
            ""
        );
        assert!(
            check(
                serde_json::json!({"authServerMetadataUrl": "http://auth.example/.well-known/x"})
            )
            .contains("oauth.authServerMetadataUrl must be an https URL")
        );
        assert_eq!(
            check(serde_json::json!({"authServerMetadataUrl": "http://127.0.0.1/.well-known/x"})),
            ""
        );
    }

    #[test]
    fn cimd_needs_the_applications_callback_check() {
        let entry = |oauth: Value| serde_json::json!({"url": "https://a.example", "oauth": oauth});
        assert_eq!(
            error_of(validate_mcp_server_config(
                "s",
                &entry(serde_json::json!({"clientRegistration": "cimd"})),
                &McpServerConfigOptions::default()
            )),
            "server \"s\": oauth.clientRegistration \"cimd\" is not supported: there are no Client ID Metadata Documents"
        );
        let checked: std::cell::RefCell<Vec<Option<String>>> = std::cell::RefCell::new(Vec::new());
        let check = |callback: Option<&str>| {
            checked.borrow_mut().push(callback.map(str::to_string));
            callback
                .filter(|url| url.ends_with("/other"))
                .map(|_| "the documents do not list it".to_string())
        };
        let options = McpServerConfigOptions {
            check_metadata_document_callback: Some(&check),
        };
        assert_eq!(
            validate_mcp_server_config(
                "s",
                &entry(serde_json::json!({"clientRegistration": "cimd"})),
                &options
            )
            .kind(),
            "http"
        );
        assert_eq!(
            error_of(validate_mcp_server_config(
                "s",
                &entry(
                    serde_json::json!({"clientRegistration": "cimd", "callbackUrl": "http://localhost/other"})
                ),
                &options
            )),
            "server \"s\": the documents do not list it"
        );
        assert_eq!(
            *checked.borrow(),
            vec![None, Some("http://localhost/other".to_string())]
        );
        assert_eq!(
            error_of(validate_mcp_server_config(
                "s",
                &entry(serde_json::json!({"clientRegistration": "cimd", "clientId": "id"})),
                &options
            )),
            "server \"s\": oauth.clientRegistration \"cimd\" cannot be combined with oauth.clientId or oauth.clientName"
        );
    }

    #[test]
    fn unknown_fields_stay_for_the_caller() {
        let entry = serde_json::json!({"command": "x", "shared": true, "runOn": "host"});
        let result = validate_mcp_server_config("s", &entry, &McpServerConfigOptions::default());
        let config = result.config().expect("valid");
        assert_eq!(config.get("shared"), Some(&Value::Bool(true)));
        assert_eq!(config.get("runOn"), Some(&Value::String("host".into())));
    }

    #[test]
    fn overrides_have_no_command_url_or_type() {
        assert!(is_mcp_server_override(
            serde_json::json!({"enabled": false})
                .as_object()
                .expect("object")
        ));
        assert!(is_mcp_server_override(&Map::new()));
        assert!(!is_mcp_server_override(
            serde_json::json!({"command": "x"})
                .as_object()
                .expect("object")
        ));
        assert!(!is_mcp_server_override(
            serde_json::json!({"url": "https://a.example"})
                .as_object()
                .expect("object")
        ));
        assert!(!is_mcp_server_override(
            serde_json::json!({"type": "stdio", "enabled": false})
                .as_object()
                .expect("object")
        ));
    }
}
