// The error shapes an MCP client reports, mirroring the original's `Error` subclasses.
//
// The original exports a class per failure (`McpError`, `McpConnectionClosedError`,
// `McpTimeoutError`, `McpAbortError`, `McpHttpError`, `McpAuthRequiredError`,
// `McpSessionExpiredError`) and callers branch with `instanceof`. A Rust enum is the same
// information as a tagged union, so `McpError` is one type with a variant per shape and
// `Display` reproduces each class's message exactly: those messages reach logs and tests.

use std::fmt;

use serde_json::Value;

/// An OAuth failure, mirroring the original's `oauth/errors.ts` classes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthError {
    /// `OAuthError`: an OAuth error response (`error`, `error_description`, `error_uri`).
    Response {
        code: String,
        message: String,
        error_uri: Option<String>,
    },
    /// `OAuthIssuerMismatchError` (RFC 9207): the `iss` parameter did not match the issuer.
    IssuerMismatch {
        expected: Option<String>,
        received: Option<String>,
    },
    /// `OAuthInsecureEndpointError`: credentials would go to a non-HTTPS endpoint.
    InsecureEndpoint { endpoint: String },
    /// `OAuthRegistrationError`: dynamic client registration was refused.
    Registration { status: u16, body: String },
    /// `McpOAuthAuthorizationRequiredError`: the user has to sign in.
    AuthorizationRequired,
    /// `McpRefreshLockBusyError`: another process holds the refresh lock.
    RefreshLockBusy,
    /// `McpSignInCancelledError`.
    Cancelled,
}

impl fmt::Display for OAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // `super(message || code)`: an empty description falls back to the code.
            Self::Response { code, message, .. } => {
                if message.is_empty() {
                    formatter.write_str(code)
                } else {
                    formatter.write_str(message)
                }
            }
            Self::IssuerMismatch { expected, received } => {
                // `format(issuer)` prints `none` for an absent issuer and JSON for a present one.
                let format = |issuer: &Option<String>| match issuer {
                    Some(issuer) => json_string(issuer),
                    None => "none".to_string(),
                };
                write!(
                    formatter,
                    "OAuth issuer mismatch: expected {}, received {}",
                    format(expected),
                    format(received)
                )
            }
            Self::InsecureEndpoint { endpoint } => write!(
                formatter,
                "Refusing to send OAuth credentials to non-HTTPS endpoint {endpoint}"
            ),
            Self::Registration { status, body } => write!(
                formatter,
                "OAuth dynamic client registration failed with status {status}: {body}"
            ),
            Self::AuthorizationRequired => {
                formatter.write_str("MCP OAuth authorization requires user interaction")
            }
            Self::RefreshLockBusy => {
                formatter.write_str("Another process is refreshing the MCP server's tokens")
            }
            Self::Cancelled => formatter.write_str("Sign-in cancelled"),
        }
    }
}

/// `JSON.stringify` of a string, which is how the issuer mismatch message quotes issuers.
fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

/// Every failure an MCP client, transport or OAuth flow reports.
#[derive(Clone, Debug)]
pub enum McpError {
    /// `McpError`: a JSON-RPC error object, or a validation failure with the same code space.
    Protocol {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    /// `McpConnectionClosedError`. The message is the original's, for example `MCP client is idle`.
    ConnectionClosed(String),
    /// `McpTimeoutError`.
    Timeout { timeout_ms: f64 },
    /// `McpAbortError`. The name on the original is `AbortError`.
    Abort(String),
    /// `McpHttpError`.
    Http {
        status: u16,
        message: String,
        body: String,
    },
    /// `McpAuthRequiredError`: 401, with the server's `WWW-Authenticate` header when it sent one.
    AuthRequired {
        body: String,
        www_authenticate: Option<String>,
    },
    /// `McpSessionExpiredError`: 404 on a request that carried a session id.
    SessionExpired { body: String },
    /// An OAuth failure.
    OAuth(OAuthError),
    /// A transport-level failure that has no more specific shape: a parse error, a closed pipe, an
    /// oversized message.
    Transport(String),
    /// An I/O failure from a program's stdio or a socket.
    Io(String),
}

impl McpError {
    /// The JSON-RPC error code, for `Protocol` errors only.
    pub fn code(&self) -> Option<i64> {
        match self {
            Self::Protocol { code, .. } => Some(*code),
            _ => None,
        }
    }

    /// The `error.data` of a JSON-RPC error object.
    pub fn data(&self) -> Option<&Value> {
        match self {
            Self::Protocol { data, .. } => data.as_ref(),
            _ => None,
        }
    }

    /// The message, as `Display` renders it.
    pub fn message(&self) -> String {
        self.to_string()
    }

    /// A `Protocol` error, the shape `new McpError(code, message, data)` builds.
    pub fn protocol(code: i64, message: impl Into<String>) -> Self {
        Self::Protocol {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// A `Protocol` error carrying `data`.
    pub fn protocol_with_data(code: i64, message: impl Into<String>, data: Value) -> Self {
        Self::Protocol {
            code,
            message: message.into(),
            data: Some(data),
        }
    }

    /// `McpConnectionClosedError` with its default message.
    pub fn connection_closed() -> Self {
        Self::ConnectionClosed("MCP connection closed".to_string())
    }

    /// `McpConnectionClosedError(message)`.
    pub fn connection_closed_with(message: impl Into<String>) -> Self {
        Self::ConnectionClosed(message.into())
    }

    /// `McpAbortError` with its default message.
    pub fn aborted() -> Self {
        Self::Abort("MCP request aborted".to_string())
    }

    /// A transport-level failure.
    pub fn transport(message: impl Into<String>) -> Self {
        Self::Transport(message.into())
    }

    /// Whether this is a timeout, the original's `instanceof McpTimeoutError`.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }

    /// Whether this is a cancellation, the original's `instanceof McpAbortError`.
    pub fn is_abort(&self) -> bool {
        matches!(self, Self::Abort(_))
    }

    /// Whether this is a closed connection, the original's `instanceof McpConnectionClosedError`.
    pub fn is_connection_closed(&self) -> bool {
        matches!(self, Self::ConnectionClosed(_))
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol { message, .. } => formatter.write_str(message),
            Self::ConnectionClosed(message) => formatter.write_str(message),
            Self::Timeout { timeout_ms } => {
                write!(formatter, "MCP request timed out after {timeout_ms}ms")
            }
            Self::Abort(message) => formatter.write_str(message),
            Self::Http { message, .. } => formatter.write_str(message),
            Self::AuthRequired { .. } => formatter.write_str("MCP server requires authentication"),
            Self::SessionExpired { .. } => formatter.write_str("MCP session expired"),
            Self::OAuth(error) => write!(formatter, "{error}"),
            Self::Transport(message) => formatter.write_str(message),
            Self::Io(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for McpError {}

impl From<std::io::Error> for McpError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<OAuthError> for McpError {
    fn from(error: OAuthError) -> Self {
        Self::OAuth(error)
    }
}

impl Default for McpError {
    fn default() -> Self {
        Self::ConnectionClosed("MCP connection closed".to_string())
    }
}

/// `String(error)`: an error's message, or the value itself, as the original's `toError` and
/// `error instanceof Error ? error.message : String(error)` both produce it.
pub fn error_message(error: &McpError) -> String {
    error.to_string()
}
