// The Codex adapter's own failures: the `CodexApiError`, `CodexProtocolError`,
// `ProviderStreamEventCallbackError` and `WebSocketCloseError` classes in
// `api/openai-codex-responses.ts`.
//
// The classification is behaviour, not bookkeeping: `isCodexNonTransportError` decides whether a
// WebSocket failure may fall back to SSE. A server-sent `error` event, malformed JSON, a failing
// `onProviderStreamEvent` hook and a closed socket all end a WebSocket request, but only the first
// three mean the connection was fine - so only those skip the fallback (and the retry). Collapsing
// them into one error type silently changes which transport a later request uses.

/// One failure of the Codex adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexError {
    /// A server-sent `error` event or `response.failed`: the request reached the server and the
    /// server refused it.
    Api {
        /// The whole message a caller reads (`Codex error: …` or the response's own message).
        message: String,
        /// The provider code, when the payload carried one.
        code: Option<String>,
    },
    /// The transport delivered something this adapter cannot read: a non-JSON frame, a stream that
    /// ended before its terminal event, an unfinished tool call.
    Protocol(String),
    /// The caller's `onProviderStreamEvent` hook failed. Wrapped so the failure is not mistaken for a
    /// transport failure and retried on another transport.
    Callback(String),
    /// The socket closed. `code` and `reason` are what the close frame carried.
    Close {
        /// The message a caller reads (`WebSocket closed …`).
        message: String,
        /// The close code, when the socket reported one.
        code: Option<u16>,
        /// The close reason, when the socket reported one.
        reason: Option<String>,
    },
    /// A plain failure: no key, a timeout, an aborted request, an unusable response.
    Message(String),
}

impl CodexError {
    /// `isCodexNonTransportError`: whether the transport worked and the failure is the API's.
    ///
    /// The original tests `instanceof` against its three error classes. A plain `Error` - including
    /// the shared stream's own shape failures - is *not* in that set, so it still counts as a
    /// transport failure and may fall back.
    #[must_use]
    pub fn is_non_transport(&self) -> bool {
        matches!(
            self,
            Self::Api { .. } | Self::Protocol(_) | Self::Callback(_)
        )
    }

    /// The message `error.message` would carry.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Api { message, .. } | Self::Protocol(message) | Self::Callback(message) => {
                message
            }
            Self::Close { message, .. } => message,
            Self::Message(message) => message,
        }
    }

    /// The class name the original's `instanceof` tests read, as a diagnostic records it.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Api { .. } => "CodexApiError",
            Self::Protocol(_) => "CodexProtocolError",
            Self::Callback(_) => "ProviderStreamEventCallbackError",
            Self::Close { .. } => "WebSocketCloseError",
            Self::Message(_) => "Error",
        }
    }

    /// The `string | number` code a diagnostic carries, when the failure has one.
    #[must_use]
    pub fn diagnostic_code(&self) -> Option<dpi_ai_core::diagnostics::DiagnosticCode> {
        match self {
            Self::Api { code, .. } => code
                .as_ref()
                .map(|code| dpi_ai_core::diagnostics::DiagnosticCode::Text(code.clone())),
            Self::Close {
                code: Some(code), ..
            } => Some(dpi_ai_core::diagnostics::DiagnosticCode::Number(
                dpi_ai_core::JsNumber::from(i64::from(*code)),
            )),
            _ => None,
        }
    }

    /// The provider code of an API failure, when the payload named one.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    /// A plain failure with a message.
    #[must_use]
    pub fn message_error(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

impl std::fmt::Display for CodexError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for CodexError {}

/// The shared stream machine's failure, as this adapter reports it.
///
/// Those failures are plain `Error`s in the original, so they are [`CodexError::Message`] and stay
/// "transport" failures for the fallback decision, as the original's `instanceof` checks make them.
impl From<crate::openai_responses::StreamFailure> for CodexError {
    fn from(failure: crate::openai_responses::StreamFailure) -> Self {
        match failure {
            crate::openai_responses::StreamFailure::Status { status, body } => {
                Self::Message(format!("{status}: {body}"))
            }
            crate::openai_responses::StreamFailure::Message(message) => Self::Message(message),
        }
    }
}

/// `CodexResponseStatus`'s accepted set: a status outside it is dropped, not passed through.
pub const CODEX_RESPONSE_STATUSES: [&str; 6] = [
    "completed",
    "incomplete",
    "failed",
    "cancelled",
    "queued",
    "in_progress",
];

/// `WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE`: the server's own "one socket at a time" refusal.
pub const WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE: &str = "websocket_connection_limit_reached";

/// `PREVIOUS_RESPONSE_NOT_FOUND_CODE`: the continuation id the server has already forgotten.
pub const PREVIOUS_RESPONSE_NOT_FOUND_CODE: &str = "previous_response_not_found";

/// `WEBSOCKET_MESSAGE_TOO_BIG_CLOSE_CODE`: the close code whose reason text is added.
pub const WEBSOCKET_MESSAGE_TOO_BIG_CLOSE_CODE: u16 = 1009;

/// `isWebSocketConnectionLimitReachedError`.
#[must_use]
pub fn is_websocket_connection_limit_reached_error(error: &CodexError) -> bool {
    error.code() == Some(WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE)
}

/// `isPreviousResponseNotFoundError`.
#[must_use]
pub fn is_previous_response_not_found_error(error: &CodexError) -> bool {
    error.code() == Some(PREVIOUS_RESPONSE_NOT_FOUND_CODE)
}

/// `normalizeCodexStatus`: an accepted status, or `None` for anything else.
///
/// The request path sends the result as the terminal response's `status`, so an unrecognised value
/// reaches `mapStopReason` as absent rather than failing the turn.
#[must_use]
pub fn normalize_codex_status(status: Option<&str>) -> Option<&'static str> {
    let status = status?;
    CODEX_RESPONSE_STATUSES
        .iter()
        .find(|candidate| **candidate == status)
        .copied()
}

/// `extractCodexEventError`: the code and message an `error` event carries, top-level or nested.
#[must_use]
pub fn extract_codex_event_error(
    event: &dpi_ai_core::json::JsonValue,
) -> (Option<String>, Option<String>) {
    let nested = event
        .get("error")
        .filter(|error| error.as_object().is_some());
    let code = event
        .get("code")
        .and_then(dpi_ai_core::json::JsonValue::as_str)
        .map(str::to_string)
        .or_else(|| {
            nested
                .and_then(|error| error.get("code"))
                .and_then(dpi_ai_core::json::JsonValue::as_str)
                .map(str::to_string)
        });
    let message = event
        .get("message")
        .and_then(dpi_ai_core::json::JsonValue::as_str)
        .map(str::to_string)
        .or_else(|| {
            nested
                .and_then(|error| error.get("message"))
                .and_then(dpi_ai_core::json::JsonValue::as_str)
                .map(str::to_string)
        });
    (code, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_api_failures_are_not_transport_failures() {
        assert!(
            CodexError::Api {
                message: "Codex error: boom".to_string(),
                code: Some("server_error".to_string())
            }
            .is_non_transport()
        );
        assert!(CodexError::Protocol("bad json".to_string()).is_non_transport());
        assert!(CodexError::Callback("hook".to_string()).is_non_transport());
    }

    #[test]
    fn a_closed_socket_and_a_plain_failure_still_fall_back() {
        assert!(
            !CodexError::Close {
                message: "WebSocket closed 1006".to_string(),
                code: Some(1006),
                reason: None
            }
            .is_non_transport()
        );
        assert!(!CodexError::Message("timeout".to_string()).is_non_transport());
        // The shared stream's own failures are plain errors, so they are transport failures.
        assert!(
            !CodexError::from(crate::openai_responses::StreamFailure::Message(
                "ended".to_string()
            ))
            .is_non_transport()
        );
    }

    #[test]
    fn a_status_outside_the_set_is_dropped() {
        assert_eq!(normalize_codex_status(Some("completed")), Some("completed"));
        assert_eq!(
            normalize_codex_status(Some("in_progress")),
            Some("in_progress")
        );
        assert_eq!(normalize_codex_status(Some("bogus")), None);
        assert_eq!(normalize_codex_status(None), None);
    }

    #[test]
    fn an_error_event_reads_its_code_and_message_top_level_or_nested() {
        let event = dpi_ai_core::json::JsonValue::parse(
            r#"{"type":"error","code":"server_error","message":"boom"}"#,
        )
        .expect("event");
        assert_eq!(
            extract_codex_event_error(&event),
            (Some("server_error".to_string()), Some("boom".to_string()))
        );
        let event = dpi_ai_core::json::JsonValue::parse(
            r#"{"type":"error","error":{"code":"bad","message":"nested"}}"#,
        )
        .expect("event");
        assert_eq!(
            extract_codex_event_error(&event),
            (Some("bad".to_string()), Some("nested".to_string()))
        );
        let event = dpi_ai_core::json::JsonValue::parse(r#"{"type":"error"}"#).expect("event");
        assert_eq!(extract_codex_event_error(&event), (None, None));
    }
}
