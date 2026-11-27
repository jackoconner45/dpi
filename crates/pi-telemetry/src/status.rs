// A span's final status: ok, or error with an optional error name and message.

/// The outcome of a span.
///
/// The original's `SpanStatus` is the tagged union `{status: "ok"} | {status: "error", error?}`,
/// which is what this enum is. `Error` keeps its optional detail because an adapter can only report
/// a thrown value's name and message when the thrown value *is* an `Error`; a thrown string has
/// neither.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpanStatus {
    /// The span completed normally.
    Ok,
    /// The span failed; `error` is the thrown value's `name` and `message` when it had them.
    Error {
        /// The error's name and message, when the failure carried them.
        error: Option<SpanError>,
    },
}

/// The name and message of the thrown value that failed a span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanError {
    /// `Error.name`, such as `"TypeError"`.
    pub name: String,
    /// `Error.message`.
    pub message: String,
}

impl SpanStatus {
    /// An `error` status without detail, which is what a non-`Error` throw records.
    pub fn error() -> SpanStatus {
        SpanStatus::Error { error: None }
    }

    /// An `error` status carrying a name and message.
    pub fn error_with(name: impl Into<String>, message: impl Into<String>) -> SpanStatus {
        SpanStatus::Error {
            error: Some(SpanError {
                name: name.into(),
                message: message.into(),
            }),
        }
    }

    /// Whether the status is `error`.
    pub fn is_error(&self) -> bool {
        matches!(self, SpanStatus::Error { .. })
    }

    /// The error detail, when the status is an error that carried any.
    pub fn error_detail(&self) -> Option<&SpanError> {
        match self {
            SpanStatus::Error { error } => error.as_ref(),
            SpanStatus::Ok => None,
        }
    }
}
