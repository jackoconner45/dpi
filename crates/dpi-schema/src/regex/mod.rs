// ECMAScript regular expressions for JSON Schema patterns: a parser, a character-set model and a
// backtracking matcher, with no dependency.
//
// The original hands `pattern` and `patternProperties` keys to V8's `RegExp` with the `u` flag. `regex`
// cannot express that dialect (no lookaround, no backreferences, Unicode-aware `\d` by default) and
// `fancy-regex` is a dependency whose syntax layer would still have to agree with V8 on which patterns
// are legal. `parse.rs` documents what is and is not implemented.

mod charset;
mod parse;

pub use parse::{Regex, SyntaxError};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regex::charset::is_word;

    #[test]
    fn a_pattern_is_shared_by_source() {
        let a = Regex::new("^a+$").unwrap();
        let b = Regex::new("^a+$").unwrap();
        assert_eq!(a.source(), b.source());
        assert!(a.test("aaa"));
        assert!(!a.test("aab"));
    }

    #[test]
    fn word_membership_is_ascii() {
        assert!(is_word('a' as u32));
        assert!(is_word('_' as u32));
        assert!(!is_word('é' as u32));
    }
}
