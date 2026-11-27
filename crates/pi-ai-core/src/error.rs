// The crate's error type.
//
// This crate does no I/O and makes no requests, so its failures are narrow: a hook that was asked
// for but not supplied, and JSON that does not have the shape the type declares. Everything a
// provider does wrong arrives as an `error` event in a stream, not as an `Err` here.

use std::fmt;

/// A failure inside this crate.
#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    /// A request hook was called but no hook was supplied.
    ///
    /// Returned instead of silently doing nothing, so a request path cannot skip a hook a caller
    /// asked for and believe it ran.
    NoHook(&'static str),
    /// JSON text did not parse, or did not have the declared shape.
    Json(String),
    /// Tool-call arguments did not validate against the tool's schema, or the tool was not found.
    ///
    /// The message is the exact text the original throws, because it is not for a human reading a
    /// log: it goes back to the model as the tool result, and the model re-issues the call from it
    /// (see [`crate::validation`]).
    ToolArguments(String),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHook(name) => write!(formatter, "no {name} hook was supplied"),
            Self::Json(message) => write!(formatter, "invalid JSON for this type: {message}"),
            // Bare, with no prefix: the original's `error.message` is what the model reads, so a
            // prefix here would change the text a model sees.
            Self::ToolArguments(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value.to_string())
    }
}

/// This crate's result type.
pub type Result<T> = std::result::Result<T, Error>;
