// JavaScript string semantics the OSC protocol encoders rely on.
//
// `String.prototype.trim` and the `\s` character class share one whitespace set, which is not
// `char::is_whitespace`: JavaScript includes the byte order mark and excludes NEL. `transform.rs`
// already owns that predicate because wrapping depends on it too, so this module only adds the
// trimming form the protocol parsers need.

use crate::transform::is_whitespace_char;

/// Trim JavaScript whitespace from both ends, as `String.prototype.trim` does.
///
/// The protocol parsers trim before matching; Rust's `str::trim` would keep a trailing U+FEFF and
/// drop a U+0085, which moves the accept/reject boundary.
pub fn trim(text: &str) -> &str {
    text.trim_matches(is_whitespace_char)
}

/// Whether a character is a C0 control, DEL or C1 control: `[\u0000-\u001f\u007f-\u009f]`.
pub fn is_control(ch: char) -> bool {
    matches!(ch, '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_matches_the_javascript_set() {
        assert_eq!(trim("\u{00a0} x \u{3000}"), "x");
        assert_eq!(trim("\u{feff}x\u{feff}"), "x");
        // NEL is not JavaScript whitespace, so it stays.
        assert_eq!(trim("\u{0085}x"), "\u{0085}x");
    }
}
