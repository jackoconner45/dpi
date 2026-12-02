// JavaScript string semantics the port depends on.
//
// `String.prototype.trim` does not trim the same set as `str::trim`: ECMAScript's WhiteSpace plus
// LineTerminator includes the BOM (U+FEFF) and excludes NEL (U+0085), while Rust's
// `char::is_whitespace` does the opposite. Server summaries and OAuth scope lists are trimmed,
// and a leading BOM in a server's `instructions` would otherwise change the summary.

/// `String.prototype.trimStart`.
pub fn trim_start(text: &str) -> &str {
    text.trim_start_matches(is_js_whitespace)
}

/// `String.prototype.trimEnd`.
pub fn trim_end(text: &str) -> &str {
    text.trim_end_matches(is_js_whitespace)
}

/// `String.prototype.trim`.
pub fn trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// Whether a character is ECMAScript `WhiteSpace` or `LineTerminator`.
pub fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'          // TAB
            | '\u{000a}'    // LF
            | '\u{000b}'    // VT
            | '\u{000c}'    // FF
            | '\u{000d}'    // CR
            | '\u{0020}'    // SP
            | '\u{00a0}'    // NBSP
            | '\u{1680}'    // OGHAM SPACE MARK
            | '\u{2000}'
            ..='\u{200a}'
            | '\u{2028}'    // LINE SEPARATOR
            | '\u{2029}'    // PARAGRAPH SEPARATOR
            | '\u{202f}'    // NARROW NBSP
            | '\u{205f}'    // MEDIUM MATHEMATICAL SPACE
            | '\u{3000}'    // IDEOGRAPHIC SPACE
            | '\u{feff}' // ZWNBSP / BOM
    )
}

/// `text.split("\n")` when only the first line is wanted, as `split("\n", 1)[0]` returns it. An
/// empty text yields one empty line, as JavaScript's `split` does.
pub fn first_line(text: &str) -> &str {
    match text.split_once('\n') {
        Some((line, _)) => line,
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bom_is_trimmed_and_nel_is_not() {
        assert_eq!(trim("\u{feff} hi "), "hi");
        assert_eq!(trim("\u{85}hi"), "\u{85}hi");
    }

    #[test]
    fn first_line_gives_the_empty_string_for_empty_text() {
        assert_eq!(first_line(""), "");
        assert_eq!(first_line("a\nb"), "a");
        assert_eq!(first_line("\n a"), "");
    }
}
