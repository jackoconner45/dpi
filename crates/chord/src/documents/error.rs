// The documents layer's one error: a declaration mistake, or a `ChordError` the original builds.
//
// The original throws plain `Error`s for the things only a developer can get wrong (an `initial()`
// that does not match its schema, a declaration that flips a slot's keyedness, a handle of another
// object, a transaction that settled) and `ChordError`s for the things an app can meet at runtime
// (`released` once the object ended or a token was sealed, `not_ready` before an activation migrated
// a document, `invalid/args` for a key the store refuses). A Rust function has one error type, so
// this union keeps the two apart where it matters: `released` and `not_ready` still cross a link as
// the codes the original gives them, and a declaration mistake stays a message.

use std::fmt;

use crate::data::ChordError;

/// Why a documents operation was refused.
#[derive(Clone, Debug, PartialEq)]
pub enum DocumentError {
    /// A declaration or definition mistake. The original throws a plain `Error`; it has no code.
    Declaration(String),
    /// A Chord failure: `released`, `not_ready` or `invalid/args`, as the original builds it.
    Chord(ChordError),
}

impl DocumentError {
    /// A declaration mistake.
    pub fn declaration(message: impl Into<String>) -> DocumentError {
        DocumentError::Declaration(message.into())
    }

    /// The wire code, when this is a `ChordError`.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            DocumentError::Declaration(_) => None,
            DocumentError::Chord(error) => Some(error.code()),
        }
    }

    /// The wire reason, when this is a `ChordError` that has one.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            DocumentError::Declaration(_) => None,
            DocumentError::Chord(error) => error.reason(),
        }
    }

    /// The message, as the original words it.
    pub fn message(&self) -> &str {
        match self {
            DocumentError::Declaration(message) => message,
            DocumentError::Chord(error) => error.message(),
        }
    }
}

impl fmt::Display for DocumentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for DocumentError {}

impl From<ChordError> for DocumentError {
    fn from(error: ChordError) -> DocumentError {
        DocumentError::Chord(error)
    }
}

impl From<crate::delta::TrackerError> for DocumentError {
    /// A tracker refusal is a declaration mistake here: the transaction only ever writes through a
    /// draft it opened, so a refusal names a path or a settled draft rather than a wire code.
    fn from(error: crate::delta::TrackerError) -> DocumentError {
        DocumentError::Declaration(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{ChordError, InvalidReason, ReleasedReason};

    #[test]
    fn a_declaration_mistake_has_no_code_and_keeps_its_message() {
        let error = DocumentError::declaration("counter: declared keyed");
        assert_eq!(error.code(), None);
        assert_eq!(error.message(), "counter: declared keyed");
        assert_eq!(error.to_string(), "counter: declared keyed");
    }

    #[test]
    fn a_chord_error_keeps_its_code_and_reason() {
        let error = DocumentError::from(ChordError::new(
            crate::data::ChordErrorKind::Released(Some(ReleasedReason::Ended)),
            "test: ended",
            None,
        ));
        assert_eq!(error.code(), Some("released"));
        assert_eq!(error.reason(), Some("ended"));
        let invalid = DocumentError::from(ChordError::invalid(
            InvalidReason::Args,
            "key: text may not contain NUL",
            None,
        ));
        assert_eq!(invalid.code(), Some("invalid"));
        assert_eq!(invalid.reason(), Some("args"));
    }

    #[test]
    fn a_tracker_refusal_is_a_declaration_mistake() {
        let error = DocumentError::from(crate::delta::TrackerError::Settled);
        assert_eq!(error.code(), None);
        assert_eq!(error.message(), "Cannot use a settled overlay");
    }
}
