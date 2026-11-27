// Text as a document key is kept: NUL refused, well-formed, and compared by code point.
//
// The original's rules live in `src/store/text.ts` (decision "Text is plain UTF-8, in code point
// order"). A keyed document's key is a store key, so it takes the same rules even though this port
// has no store yet: a key that memory accepts and a store would refuse is a key two sides disagree
// about.
//
// Two notes for the port:
//
// * A Rust `str` is always well-formed, so `toWellFormed` has nothing to repair: only NUL is left to
//   refuse. (A JavaScript `storedText` also replaces a lone surrogate with U+FFFD; that value cannot
//   be built here.)
// * `compareText` compares by code point, *not* by UTF-16 code unit. Rust's `str` order is UTF-8 byte
//   order, which for well-formed text is code point order, so `cmp` is the original's comparison.
//   `data::js::compare_strings` is the other order and must not be used here.

use std::cmp::Ordering;

use crate::data::{ChordError, InvalidReason};
use crate::documents::error::DocumentError;

/// `text` as the store keeps it: NUL refused `invalid/args` (`what` names the value).
pub fn stored_text(text: &str, what: &str) -> Result<String, DocumentError> {
    if text.contains('\0') {
        return Err(DocumentError::from(ChordError::invalid(
            InvalidReason::Args,
            format!("{what}: text may not contain NUL"),
            None,
        )));
    }
    Ok(text.to_string())
}

/// Compares two stored strings by code point: negative, zero or positive.
pub fn compare_text(left: &str, right: &str) -> Ordering {
    left.cmp(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nul_is_refused_in_a_stored_key_and_named() {
        let error = stored_text("a\0b", "notes: key").unwrap_err();
        assert_eq!(error.code(), Some("invalid"));
        assert_eq!(error.reason(), Some("args"));
        assert_eq!(error.message(), "notes: key: text may not contain NUL");
        assert_eq!(stored_text("a b", "notes: key").expect("kept"), "a b");
    }

    #[test]
    fn stored_keys_compare_by_code_point_not_by_utf16_code_unit() {
        // U+E000 is below U+1F600 by code point, above it as a UTF-16 code unit.
        assert_eq!(compare_text("\u{E000}", "\u{1F600}"), Ordering::Less);
        assert_eq!(
            crate::data::js::compare_strings("\u{E000}", "\u{1F600}"),
            Ordering::Greater
        );
        assert_eq!(compare_text("abc", "abd"), Ordering::Less);
        assert_eq!(compare_text("abc", "abc"), Ordering::Equal);
        assert_eq!(compare_text("b", "abc"), Ordering::Greater);
    }
}
