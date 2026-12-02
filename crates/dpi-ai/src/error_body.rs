// Normalising a provider's thrown error into the message a caller reads.
//
// `utils/error-body.ts` exists because a gateway may return a non-2xx response whose body its SDK
// cannot fold into `error.message`, leaving a caller with `"403 status code (no body)"`. The module
// probes the SDK field shapes for a status and a body and composes the display string.
//
// The port's transport reports a non-2xx response as [`crate::http::HttpError::Status`] with the
// body already read, so the probe has one shape to handle here instead of four SDK ones: a status
// error is already normalised. What remains is the text composition (`formatProviderError`), the
// truncation, and the cause walk for a transport failure, where the useful reason sits in a nested
// `cause` chain that Rust clients flatten into one message.

use dpi_ai_core::JsNumber;

use crate::http::HttpError;
use crate::js;

/// `MAX_PROVIDER_ERROR_BODY_CHARS`: the longest body text a message carries.
pub const MAX_PROVIDER_ERROR_BODY_CHARS: usize = 4000;

/// `NormalizedProviderError`: a status, a body, and the message a caller sees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NormalizedProviderError {
    /// HTTP status, when one could be extracted.
    pub status: Option<u16>,
    /// The trimmed, truncated body, when there was one.
    pub body: Option<String>,
    /// The message text.
    pub message: String,
    /// True when `message` already contains the body, so it must not be printed twice.
    pub message_carries_body: bool,
}

impl NormalizedProviderError {
    /// A normalised form of a transport-level error: a message and nothing else.
    #[must_use]
    pub fn from_message(message: impl Into<String>) -> Self {
        Self {
            status: None,
            body: None,
            message: message.into(),
            message_carries_body: false,
        }
    }
}

/// `normalizeProviderError` for the port's one error shape.
#[must_use]
pub fn normalize_provider_error(error: &HttpError) -> NormalizedProviderError {
    match error {
        HttpError::Status {
            status,
            status_text,
            body,
            ..
        } => {
            let trimmed = js::trim(body);
            let body = if trimmed.is_empty() {
                None
            } else {
                Some(truncate_error_text(trimmed, MAX_PROVIDER_ERROR_BODY_CHARS))
            };
            let message = if status_text.is_empty() {
                format!("Request failed with status {status}")
            } else {
                status_text.clone()
            };
            // `error.message.includes(body)`: when the status text already carries the body there is
            // nothing to add. A status text never does in practice, but the flag keeps the contract.
            let message_carries_body = body
                .as_ref()
                .is_none_or(|body| message.contains(body.as_str()));
            NormalizedProviderError {
                status: Some(*status),
                body,
                message,
                message_carries_body,
            }
        }
        HttpError::Aborted => NormalizedProviderError::from_message("Request aborted"),
        HttpError::Transport(message) => NormalizedProviderError::from_message(message.clone()),
    }
}

/// `formatThrownValue`: the message of a non-error throw, or `String(value)`.
#[must_use]
pub fn format_thrown_value(value: &str) -> String {
    value.to_string()
}

/// `formatProviderError`: compose the display string.
///
/// With no prefix the forms are `"<status>: <body>"` and, when the message already carries the body,
/// the message alone. A prefix qualifies the status when there is one.
#[must_use]
pub fn format_provider_error(norm: &NormalizedProviderError, prefix: Option<&str>) -> String {
    match (&norm.body, norm.status) {
        (Some(body), Some(status)) if !norm.message_carries_body => match prefix {
            Some(prefix) => format!("{prefix} ({status}): {body}"),
            None => format!("{status}: {body}"),
        },
        (_, Some(status)) => match prefix {
            Some(prefix) => format!("{prefix} ({status}): {}", norm.message),
            None => norm.message.clone(),
        },
        (_, None) => norm.message.clone(),
    }
}

/// `truncateErrorText`: cut `text` to `max_chars` UTF-16 units and note how much was dropped.
#[must_use]
pub fn truncate_error_text(text: &str, max_chars: usize) -> String {
    let length = js::utf16_len(text);
    if length <= max_chars {
        return text.to_string();
    }
    let (head, _) = js::slice_utf16(text, 0, max_chars);
    format!("{head}... [truncated {} chars]", length - max_chars)
}

/// `withCauseDetail`: append the deepest cause's reason to a transport error's message.
///
/// The original walks an `Error.cause` chain up to five deep. `reqwest`'s message already contains
/// each nested reason, so the walk is a no-op here; this exists so a caller with its own error text
/// can apply the same rule, and so the function is findable from the original's name.
#[must_use]
pub fn with_cause_detail(message: &str, cause: Option<&str>) -> String {
    let Some(cause) = cause.map(js::trim).filter(|cause| !cause.is_empty()) else {
        return message.to_string();
    };
    if message.contains(cause) {
        return message.to_string();
    }
    if message.is_empty() {
        cause.to_string()
    } else {
        format!("{message}: {cause}")
    }
}

/// `safeJsonStringify` for a value the port already holds as text.
///
/// The original stringifies an arbitrary thrown value. A provider here only ever has JSON text or a
/// message, so the text is used as-is; the function exists so the call sites read like the original.
#[must_use]
pub fn safe_json_stringify(text: &str) -> String {
    text.to_string()
}

/// The status as a [`JsNumber`], for a diagnostic `details.status`.
#[must_use]
pub fn status_number(status: u16) -> JsNumber {
    JsNumber::from(i64::from(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_error(status: u16, text: &str, body: &str) -> HttpError {
        HttpError::Status {
            status,
            status_text: text.to_string(),
            headers: crate::headers::Headers::new(),
            body: body.to_string(),
        }
    }

    #[test]
    fn a_status_error_with_a_body_composes_status_and_body() {
        let norm = normalize_provider_error(&status_error(401, "Unauthorized", "token expired"));
        assert_eq!(format_provider_error(&norm, None), "401: token expired");
        assert_eq!(
            format_provider_error(&norm, Some("Mistral API error")),
            "Mistral API error (401): token expired"
        );
    }

    #[test]
    fn an_empty_body_leaves_the_message_alone() {
        let norm = normalize_provider_error(&status_error(500, "Internal Server Error", "  \n"));
        assert_eq!(norm.body, None);
        assert_eq!(format_provider_error(&norm, None), "Internal Server Error");
    }

    #[test]
    fn a_long_body_is_truncated_with_a_note() {
        let body = "x".repeat(MAX_PROVIDER_ERROR_BODY_CHARS + 5);
        let norm = normalize_provider_error(&status_error(500, "boom", &body));
        let normalized_body = norm.body.expect("a body");
        assert!(normalized_body.ends_with("... [truncated 5 chars]"));
        assert_eq!(
            js::utf16_len(&normalized_body),
            MAX_PROVIDER_ERROR_BODY_CHARS + 23
        );
    }

    #[test]
    fn truncation_counts_utf16_units() {
        let text = "a🙈b";
        // Four UTF-16 units, so a cap of three keeps `a` plus the whole emoji and drops `b`.
        assert_eq!(truncate_error_text(text, 3), "a🙈... [truncated 1 chars]");
        assert_eq!(truncate_error_text(text, 4), text);
    }

    #[test]
    fn a_transport_error_is_its_message() {
        let norm = normalize_provider_error(&HttpError::Transport("connect refused".to_string()));
        assert_eq!(norm.status, None);
        assert_eq!(format_provider_error(&norm, None), "connect refused");
    }

    #[test]
    fn a_cause_is_appended_once() {
        assert_eq!(
            with_cause_detail("fetch failed", Some("ECONNREFUSED")),
            "fetch failed: ECONNREFUSED"
        );
        assert_eq!(
            with_cause_detail("fetch failed: ECONNREFUSED", Some("ECONNREFUSED")),
            "fetch failed: ECONNREFUSED"
        );
        assert_eq!(with_cause_detail("fetch failed", None), "fetch failed");
    }
}
